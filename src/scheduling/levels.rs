//! Exact least-in-flight selection for interchangeable handlers.
//!
//! Serial replicas use a free list. Small multiplexed pools check at most
//! 16 counters. Large pools keep a circular FIFO per occupied load level.
//! A unit increment/decrement can move only to an adjacent level or
//! create one next to the old one. No allocation on the request path.

const NONE: usize = usize::MAX;

/// Keep the same exact minimum for every representation. Serial handlers
/// need only their free indices. For very small multiplexed pools, the whole
/// counter array fits in two 64-byte cache lines on 64-bit targets.
pub(super) enum Selector {
    Serial {
        count: usize,
        free: std::collections::VecDeque<usize>,
    },
    Small {
        count: usize,
        cursor: usize,
    },
    Indexed(Levels),
}

impl Selector {
    pub(super) fn new(slots: &[usize], limit: usize) -> Self {
        let count = slots.len();
        if limit == 1 {
            let mut free = std::collections::VecDeque::with_capacity(count);
            free.extend((0..count).filter(|&i| slots[i] == 0));
            Self::Serial { count, free }
        } else if count <= 16 {
            Self::Small { count, cursor: 0 }
        } else {
            Self::Indexed(Levels::new(slots))
        }
    }

    /// Reuse the allocation when a fixed serial pool becomes saturated.
    pub(super) fn reset_serial(&mut self, slots: &[usize], cursor: usize) {
        let Self::Serial { count, free } = self else {
            unreachable!()
        };
        debug_assert_eq!(*count, slots.len());
        free.clear();
        free.extend((cursor..*count).chain(0..cursor).filter(|&i| slots[i] == 0));
    }

    pub(super) fn least(&self, slots: &[usize]) -> Option<usize> {
        match self {
            Self::Serial { free, .. } => free.front().copied(),
            Self::Indexed(index) => Some(index.least()),
            Self::Small { count, cursor } => {
                let mut best = *cursor;
                for i in (*cursor + 1..*count).chain(0..*cursor) {
                    if slots[best] == 0 {
                        break;
                    }
                    if slots[i] < slots[best] {
                        best = i;
                    }
                }
                Some(best)
            }
        }
    }

    pub(super) fn changed(&mut self, slots: &[usize], slot: usize, increased: bool) {
        match self {
            Self::Serial { count, free } if slot < *count => {
                if increased {
                    let front = free.pop_front();
                    debug_assert_eq!(front, Some(slot));
                } else {
                    free.push_back(slot);
                }
            }
            Self::Indexed(index) => index.changed(slots, slot, increased),
            Self::Small { count, cursor } if increased => {
                *cursor = if slot + 1 == *count { 0 } else { slot + 1 };
            }
            _ => {}
        }
    }
}

#[derive(Clone, Copy)]
struct Member {
    level: usize,
    prev: usize,
    next: usize,
}

#[derive(Clone, Copy)]
struct Level {
    head: usize,
    lower: usize,
    higher: usize,
}

pub(super) struct Levels {
    members: Vec<Member>,
    levels: Vec<Level>,
    unused: Vec<usize>,
    minimum: usize,
}

impl Levels {
    /// Only creation, publication and rollback of a resize rebuild the index.
    pub(super) fn new(slots: &[usize]) -> Self {
        debug_assert!(!slots.is_empty());
        let mut order: Vec<_> = (0..slots.len()).collect();
        order.sort_unstable_by_key(|&slot| (slots[slot], slot));
        let mut this = Self {
            members: vec![
                Member {
                    level: NONE,
                    prev: NONE,
                    next: NONE
                };
                slots.len()
            ],
            levels: Vec::with_capacity(slots.len()),
            unused: Vec::with_capacity(slots.len()),
            minimum: NONE,
        };
        let mut last = NONE;
        for slot in order {
            if last == NONE || slots[this.levels[last].head] != slots[slot] {
                last = this.insert_level(last, NONE, slot);
            } else {
                this.append(last, slot);
            }
        }
        this
    }

    pub(super) fn least(&self) -> usize {
        self.levels[self.minimum].head
    }

    fn append(&mut self, level: usize, slot: usize) {
        let head = self.levels[level].head;
        let tail = self.members[head].prev;
        self.members[tail].next = slot;
        self.members[head].prev = slot;
        self.members[slot] = Member {
            level,
            prev: tail,
            next: head,
        };
    }

    fn link(&mut self, lower: usize, higher: usize) {
        if lower == NONE {
            self.minimum = higher;
        } else {
            self.levels[lower].higher = higher;
        }
        if higher != NONE {
            self.levels[higher].lower = lower;
        }
    }

    fn insert_level(&mut self, lower: usize, higher: usize, slot: usize) -> usize {
        let item = Level {
            head: slot,
            lower,
            higher,
        };
        let index = if let Some(i) = self.unused.pop() {
            self.levels[i] = item;
            i
        } else {
            self.levels.push(item);
            self.levels.len() - 1
        };
        self.link(lower, index);
        self.link(index, higher);
        self.members[slot] = Member {
            level: index,
            prev: slot,
            next: slot,
        };
        index
    }

    /// Called after a single in-flight counter changed by exactly one.
    pub(super) fn changed(&mut self, slots: &[usize], slot: usize, increased: bool) {
        if slot >= self.members.len() {
            // Draining handlers are deliberately absent from the index.
            return;
        }
        let Member { level, prev, next } = self.members[slot];
        let Level {
            head,
            lower,
            higher,
        } = self.levels[level];
        let target = if increased { higher } else { lower };
        let joins = target != NONE && slots[self.levels[target].head] == slots[slot];

        if next == slot {
            if !joins {
                // The only member changed load. Its position is still correct.
                return;
            }
            self.link(lower, higher);
            self.unused.push(level);
        } else {
            self.members[prev].next = next;
            self.members[next].prev = prev;
            if head == slot {
                self.levels[level].head = next;
            }
        }
        if joins {
            self.append(target, slot);
        } else if increased {
            self.insert_level(level, higher, slot);
        } else {
            self.insert_level(lower, level, slot);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verify(index: &Levels, loads: &[usize]) {
        let mut seen = vec![false; loads.len()];
        let mut previous = NONE;
        let mut current = index.minimum;
        let mut active = 0;
        while current != NONE {
            let Level {
                head,
                lower,
                higher,
            } = index.levels[current];
            assert_eq!(lower, previous);
            if previous != NONE {
                assert!(loads[index.levels[previous].head] < loads[head]);
            }
            let mut i = head;
            loop {
                assert!(!std::mem::replace(&mut seen[i], true));
                assert_eq!(index.members[i].level, current);
                assert_eq!(loads[i], loads[head]);
                let next = index.members[i].next;
                assert_eq!(index.members[next].prev, i);
                i = next;
                if i == head {
                    break;
                }
            }
            previous = current;
            current = higher;
            active += 1;
        }
        assert_eq!(index.unused.len() + active, index.levels.len());
        assert!(index.levels.len() <= loads.len());
        assert!(seen.into_iter().all(|x| x));
        assert_eq!(loads[index.least()], *loads.iter().min().unwrap());
    }

    #[test]
    fn arrivals_and_arbitrary_returns_match_a_scan_and_keep_one_copy_per_member() {
        let mut x = 37_u64;
        for n in [1, 2, 3, 4, 7, 31, 128] {
            let mut counts: Vec<_> = (0..n).map(|i| i % 5).collect();
            let mut index = Levels::new(&counts);
            let caps = (
                index.members.capacity(),
                index.levels.capacity(),
                index.unused.capacity(),
            );
            for step in 0..2048 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                let i = if step % 3 == 0 {
                    index.least()
                } else {
                    (x >> 16) as usize % n
                };
                let inc = counts[i] == 0 || x >> 63 != 0;
                if inc {
                    counts[i] += 1;
                } else {
                    counts[i] -= 1;
                }
                index.changed(&counts, i, inc);
                verify(&index, &counts);
            }
            assert_eq!(
                caps,
                (
                    index.members.capacity(),
                    index.levels.capacity(),
                    index.unused.capacity()
                )
            );
        }
    }

    #[test]
    fn ties_rotate_and_sparse_counters_do_not_allocate_by_load() {
        let mut counts = [usize::MAX - 2; 3];
        let mut index = Levels::new(&counts);
        for turn in 0..12 {
            let i = index.least();
            assert_eq!(i, turn % 3);
            counts[i] += 1;
            index.changed(&counts, i, true);
            counts[i] -= 1;
            index.changed(&counts, i, false);
            verify(&index, &counts);
        }
    }
}

#[test]
fn selection_and_resize_follow_exact_minima_across_all_representations() {
    // Includes both sides of the small-pool boundary and arbitrary completion
    // order. A removed suffix can still have unreturned old calls.
    let mut x = 53_u64;
    for limit in [1usize, 2, 5] {
        for count in [2usize, 3, 15, 16, 17, 32, 65, 256] {
            let mut loads = vec![0usize; count + 1];
            let mut select = Selector::new(&loads[..count], limit);
            for k in 0..1024 {
                x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                let min = *loads[..count].iter().min().unwrap();
                let candidate = select.least(&loads);
                if min < limit {
                    assert_eq!(loads[candidate.unwrap()], min);
                }
                if min < limit && (x >> 63 == 0 || min == 0) {
                    let i = candidate.unwrap();
                    loads[i] += 1;
                    select.changed(&loads, i, true);
                } else {
                    let i = (x >> 16) as usize % count;
                    if loads[i] != 0 {
                        loads[i] -= 1;
                        select.changed(&loads, i, false);
                    }
                }
                if k % 37 == 0 {
                    select = Selector::new(&loads[..count], limit);
                    select.changed(&loads, count, false);
                }
            }
        }
    }
}
