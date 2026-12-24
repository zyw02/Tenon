//! Array-backed FIFO lists for all destinations of one worker. A hole from
//! any destination is immediately reusable by any other one. No tombstones,
//! raw pointers, per-ticket heap nodes, or scans to cancel a waiting call.
use super::QueueTicket;
use std::num::NonZeroU64;
const END: usize = usize::MAX;

pub(super) struct List {
    first: usize,
    last: usize,
    pub(super) len: usize,
    identity: u64,
}

impl List {
    pub(super) fn empty() -> Self {
        Self {
            first: END,
            last: END,
            len: 0,
            identity: 0,
        }
    }
}

struct Cell<T> {
    prev: usize,
    next: usize,
    live: Option<(NonZeroU64, u64, usize, T)>,
}

pub(super) struct Arena<T> {
    cells: Vec<Cell<T>>,
    free: usize,
}

impl<T> Arena<T> {
    pub(super) fn new() -> Self {
        Self {
            cells: Vec::new(),
            free: END,
        }
    }

    pub(super) fn push(
        &mut self,
        list: &mut List,
        queue: NonZeroU64,
        id: NonZeroU64,
        bytes: usize,
        item: T,
    ) -> QueueTicket {
        let i = if self.free == END {
            self.cells.push(Cell {
                prev: END,
                next: END,
                live: None,
            });
            self.cells.len() - 1
        } else {
            let i = self.free;
            self.free = self.cells[i].next;
            i
        };
        if list.len == 0 {
            list.first = i;
            list.identity = id.get();
        } else {
            self.cells[list.last].next = i;
        }
        self.cells[i] = Cell {
            prev: list.last,
            next: END,
            live: Some((id, list.identity, bytes, item)),
        };
        list.len += 1;
        list.last = i;
        QueueTicket {
            queue,
            id,
            index: i,
        }
    }

    pub(super) fn reclaim_idle(&mut self) {
        // Retain only the initial allocation for isolated waiters. A long
        // lived connection should not pin its historical peak after a burst.
        if self.cells.len() > 1 {
            *self = Self::new();
        }
    }

    pub(super) fn front(&self, list: &List) -> &T {
        &self.cells[list.first].live.as_ref().expect("queued item").3
    }
    pub(super) fn pop(&mut self, list: &mut List) -> (usize, T) {
        self.unlink(list, list.first)
    }
    pub(super) fn remove(&mut self, list: &mut List, ticket: QueueTicket) -> Option<(usize, T)> {
        let (id, owner, ..) = self.cells.get(ticket.index)?.live.as_ref()?;
        if *id != ticket.id || *owner != list.identity {
            return None;
        }
        Some(self.unlink(list, ticket.index))
    }
    fn unlink(&mut self, list: &mut List, i: usize) -> (usize, T) {
        let cell = &mut self.cells[i];
        let (_, _, bytes, item) = cell.live.take().expect("queued item");
        let (prev, next) = (cell.prev, cell.next);
        cell.next = self.free;
        self.free = i;
        if prev == END {
            list.first = next;
        } else {
            self.cells[prev].next = next;
        }
        if next == END {
            list.last = prev;
        } else {
            self.cells[next].prev = prev;
        }
        list.len -= 1;
        (bytes, item)
    }
    pub(super) fn iter(&self) -> impl Iterator<Item = &T> {
        self.cells
            .iter()
            .filter_map(|c| c.live.as_ref().map(|(_, _, _, value)| value))
    }
}
