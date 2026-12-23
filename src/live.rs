//! Writing a block that is still growing without undoing what the user did
//! to it meanwhile.
//!
//! The tracker writes the open block (and a running timer or focus session)
//! again and again as it grows. Between two writes the user may have added a
//! note, set a project, split, merged or deleted it in the window. A
//! [`LiveBlock`] looks at the stored version first:
//! - details set by hand and a changed start are kept, only the end moves;
//! - after a split or merge, the piece that ends where the block ended grows on;
//! - a block that was deleted, or cut short, stays that way: the caller is told
//!   and starts a new block from now on.

use crate::model::{Block, BlockId, Kind};
use crate::store::Store;
use std::io;

#[derive(Clone, Copy, Debug)]
struct Written {
    /// The id the caller uses.
    source: BlockId,
    /// The id it has in the store (another one after a split or merge).
    stored: BlockId,
    end: i64,
    kind: Kind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    Written,
    /// The user deleted or cut the stored block: nothing was written.
    Removed,
}

#[derive(Default, Debug)]
pub struct LiveBlock {
    last: Option<Written>,
    /// The block the user removed most recently; later writes of it are ignored.
    removed: Option<BlockId>,
}

/// The stored block that should keep growing, if the user left one.
fn find(store: &mut Store, w: &Written) -> Option<Block> {
    let own = store.get(w.stored);
    if let Some(b) = own.filter(|b| b.end >= w.end) {
        return Some(b);
    }
    // Split or merged: another block of the same kind now ends there.
    store
        .range(w.end - 1, w.end)
        .into_iter()
        .rev()
        .find(|b| b.end == w.end && b.kind == w.kind)
}

impl LiveBlock {
    /// Writes `block`, which is new or a grown (or shrunk) version of the one
    /// written last.
    pub fn put(&mut self, store: &mut Store, block: &Block) -> io::Result<Outcome> {
        if self.removed == Some(block.id) {
            return Ok(Outcome::Removed);
        }
        let Some(last) = self.last.filter(|w| w.source == block.id) else {
            store.put(block)?;
            self.last = Some(Written {
                source: block.id,
                stored: block.id,
                end: block.end,
                kind: block.kind,
            });
            return Ok(Outcome::Written);
        };
        let Some(mut stored) = find(store, &last) else {
            self.last = None;
            self.removed = Some(block.id);
            return Ok(Outcome::Removed);
        };
        if stored.end != block.end {
            stored.end = block.end;
            if stored.end > stored.start {
                store.put(&stored)?;
            } else {
                // Cut back to before the start the user gave it.
                store.delete(stored.id)?;
                self.last = None;
                self.removed = Some(block.id);
                return Ok(Outcome::Removed);
            }
        }
        self.last = Some(Written {
            source: block.id,
            stored: stored.id,
            end: stored.end,
            kind: stored.kind,
        });
        Ok(Outcome::Written)
    }

    /// Whether the user removed the block since it was written. Told once.
    pub fn check(&mut self, store: &mut Store) -> Option<BlockId> {
        let last = self.last?;
        if find(store, &last).is_some() {
            return None;
        }
        self.last = None;
        self.removed = Some(last.source);
        Some(last.source)
    }

    /// The stored id of a block; `None` when the user removed it.
    pub fn stored_id(&self, source: BlockId) -> Option<BlockId> {
        if self.removed == Some(source) {
            return None;
        }
        Some(
            self.last
                .filter(|w| w.source == source)
                .map_or(source, |w| w.stored),
        )
    }

    /// The stored version of the block written last.
    pub fn stored(&self, store: &mut Store) -> Option<Block> {
        store.get(self.last?.stored)
    }

    /// Removes the block from the store.
    pub fn delete(&mut self, store: &mut Store, source: BlockId) -> io::Result<()> {
        if let Some(id) = self.stored_id(source) {
            store.delete(id)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::edit;

    const T: i64 = 1_790_000_000;

    fn block(end: i64) -> Block {
        Block {
            id: 7,
            start: T,
            end: T + end,
            exe: "editor.exe".into(),
            title: "doc".into(),
            ..Default::default()
        }
    }

    fn all(store: &mut Store) -> Vec<Block> {
        store.range(i64::MIN, i64::MAX)
    }

    #[test]
    fn notes_and_projects_survive_growing() {
        let mut store = Store::in_memory();
        let mut live = LiveBlock::default();
        live.put(&mut store, &block(60)).unwrap();
        let mut edited = store.get(7).unwrap();
        edited.note = "with Sam".into();
        edited.project = Some("atlas".into());
        edited.start = T + 20;
        store.put(&edited).unwrap();
        assert_eq!(live.check(&mut store), None);
        assert_eq!(live.put(&mut store, &block(120)).unwrap(), Outcome::Written);
        let b = store.get(7).unwrap();
        assert_eq!((b.start, b.end), (T + 20, T + 120));
        assert_eq!(b.note, "with Sam");
        assert_eq!(b.project.as_deref(), Some("atlas"));
        // Idle: the block is cut back to the last input.
        live.put(&mut store, &block(90)).unwrap();
        assert_eq!(store.get(7).unwrap().end, T + 90);
    }

    #[test]
    fn a_deleted_block_does_not_come_back() {
        let mut store = Store::in_memory();
        let mut live = LiveBlock::default();
        live.put(&mut store, &block(600)).unwrap();
        // "Delete the last five minutes" while the block is still growing.
        store.delete_range(T + 300, T + 601).unwrap();
        assert_eq!(live.check(&mut store), Some(7));
        assert_eq!(live.check(&mut store), None);
        assert_eq!(live.stored_id(7), None);
        assert_eq!(live.put(&mut store, &block(660)).unwrap(), Outcome::Removed);
        let left = all(&mut store);
        assert_eq!(left.len(), 1);
        assert_eq!((left[0].start, left[0].end), (T, T + 300));
        // Also when the write comes before the check.
        let mut live = LiveBlock::default();
        let other = Block {
            id: 8,
            start: T + 700,
            end: T + 760,
            ..block(0)
        };
        live.put(&mut store, &other).unwrap();
        store.delete(8).unwrap();
        let grown = Block {
            end: T + 800,
            ..other
        };
        assert_eq!(live.put(&mut store, &grown).unwrap(), Outcome::Removed);
        assert_eq!(all(&mut store).len(), 1);
    }

    #[test]
    fn the_right_piece_grows_after_a_split_or_merge() {
        let mut store = Store::in_memory();
        let mut live = LiveBlock::default();
        live.put(&mut store, &block(600)).unwrap();
        let (a, b) = edit::split(&store.get(7).unwrap(), T + 200).unwrap();
        store.put(&a).unwrap();
        store.put(&b).unwrap();
        live.put(&mut store, &block(660)).unwrap();
        let v = all(&mut store);
        assert_eq!(v.len(), 2);
        assert_eq!((v[0].start, v[0].end), (T, T + 200));
        assert_eq!((v[1].start, v[1].end), (T + 200, T + 660));
        assert_eq!(live.stored_id(7), Some(b.id));
        // Merged again: the merged block keeps the first id and grows on.
        let (merged, remove) = edit::merge(&v).unwrap();
        store.put(&merged).unwrap();
        for id in remove {
            store.delete(id).unwrap();
        }
        live.put(&mut store, &block(700)).unwrap();
        let v = all(&mut store);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].start, v[0].end), (T, T + 700));
    }

    #[test]
    fn a_timer_does_not_adopt_the_tracked_block() {
        let mut store = Store::in_memory();
        store.put(&block(60)).unwrap();
        let mut live = LiveBlock::default();
        let timer = Block {
            id: 9,
            kind: Kind::Timer,
            ..block(60)
        };
        live.put(&mut store, &timer).unwrap();
        store.delete(9).unwrap();
        let grown = Block {
            end: T + 120,
            ..timer
        };
        assert_eq!(live.put(&mut store, &grown).unwrap(), Outcome::Removed);
        assert_eq!(all(&mut store).len(), 1);
    }
}
