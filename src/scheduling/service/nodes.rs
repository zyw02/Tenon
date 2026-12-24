//! One intrusive FIFO per ordinary flow or ordered key. One Waiting guard
//! owns a cell until claim or drop. Wakes carry no index. Ordering uses a
//! separate, monotone serial, never the physical index of a recycled cell.
use super::{Node, WakeBatch};

#[derive(Default)]
pub(in crate::scheduling) struct Nodes {
    slots: Vec<Cell>,
    free: u64,
    count: usize,
}

enum Cell {
    Free(u64),
    Live(Node),
}

#[derive(Default, Clone, Copy)]
pub(in crate::scheduling) struct Line {
    pub(in crate::scheduling) first: u64,
    pub(super) last: u64,
}

#[derive(Default, Clone, Copy)]
pub(in crate::scheduling) struct Links {
    prev: u64,
    next: u64,
}

impl Line {
    pub(in crate::scheduling) fn append(&mut self, id: u64, nodes: &mut Nodes) -> Links {
        let prev = std::mem::replace(&mut self.last, id);
        if prev == 0 {
            self.first = id;
        } else {
            nodes.get_mut(&prev).unwrap().links.next = id;
        }
        Links { prev, next: 0 }
    }

    pub(in crate::scheduling) fn unlink(&mut self, Links { prev, next }: Links, nodes: &mut Nodes) {
        if prev == 0 {
            self.first = next;
        } else {
            nodes.get_mut(&prev).unwrap().links.next = next;
        }
        if next == 0 {
            self.last = prev;
        } else {
            nodes.get_mut(&next).unwrap().links.prev = prev;
        }
    }
}

impl Nodes {
    // Zero terminates a FIFO. Choose and fill a slot under the same lock.
    pub(super) fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub(super) fn next(&self) -> u64 {
        if self.free == 0 {
            self.slots.len() as u64 + 1
        } else {
            self.free
        }
    }

    pub(super) fn insert(&mut self, id: u64, node: Node) {
        debug_assert_eq!(id, self.next());
        if self.free == 0 {
            self.slots.push(Cell::Live(node));
        } else {
            let cell = &mut self.slots[id as usize - 1];
            let Cell::Free(next) = *cell else {
                unreachable!("occupied queue slot")
            };
            self.free = next;
            *cell = Cell::Live(node);
        }
        self.count += 1;
    }

    pub(super) fn get_mut(&mut self, id: &u64) -> Option<&mut Node> {
        match self.slots.get_mut(*id as usize - 1)? {
            Cell::Live(n) => Some(n),
            Cell::Free(_) => None,
        }
    }

    pub(super) fn remove(&mut self, id: &u64) -> Option<Node> {
        let cell = self.slots.get_mut(*id as usize - 1)?;
        if matches!(cell, Cell::Free(_)) {
            return None;
        }
        let Cell::Live(node) = std::mem::replace(cell, Cell::Free(self.free)) else {
            unreachable!()
        };
        self.count -= 1;
        self.free = *id;
        if self.count == 0 {
            self.slots = Vec::new();
            self.free = 0;
        }
        Some(node)
    }

    pub(super) fn recheck(&mut self, wakes: &mut WakeBatch) {
        for cell in &mut self.slots {
            if let Cell::Live(n) = cell
                && let Some(waker) = n.waker.take()
            {
                wakes.push(waker);
            }
        }
    }
}
