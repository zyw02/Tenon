//! Intrusive FIFO per source. A single source needs neither a map nor a
//! rotation index. With multiple sources only insertion and last removal
//! use the lookup map. Handoff and cancellation use stable local indices.
//! A slot is recycled only when no queued waiter can still refer to it.
use super::{Arc, Flow, Line, Links, Nodes};
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Fair(Roster);

#[derive(Default)]
enum Roster {
    #[default]
    Empty,
    One(Flow, Line),
    Many(Box<Ring>),
}

struct Group {
    flow: Flow,
    line: Line,
    prev: usize,
    next: usize,
}
enum Cell {
    Vacant(Option<usize>),
    Live(Group),
}
#[derive(Default)]
struct Ring {
    by_flow: HashMap<Flow, usize>,
    slots: Vec<Cell>,
    first: usize,
    free: Option<usize>,
}
impl Ring {
    fn get(&mut self, index: usize) -> &mut Group {
        let Cell::Live(g) = &mut self.slots[index] else {
            unreachable!("empty rotation slot")
        };
        g
    }
    fn insert(&mut self, flow: Flow, line: Line) -> usize {
        let index = self.free.unwrap_or(self.slots.len());
        let (prev, next) = if self.by_flow.is_empty() {
            self.first = index;
            (index, index)
        } else {
            let head = self.first;
            let tail = self.get(head).prev;
            self.get(head).prev = index;
            self.get(tail).next = index;
            (tail, head)
        };
        self.by_flow.insert(flow.clone(), index);
        let item = Cell::Live(Group {
            flow,
            line,
            prev,
            next,
        });
        if index == self.slots.len() {
            self.slots.push(item);
        } else {
            let Cell::Vacant(free) = std::mem::replace(&mut self.slots[index], item) else {
                unreachable!("duplicate rotation slot")
            };
            self.free = free;
        }
        index
    }
    fn remove(&mut self, index: usize) {
        let Cell::Live(g) = std::mem::replace(&mut self.slots[index], Cell::Vacant(self.free))
        else {
            unreachable!("removed twice")
        };
        self.free = Some(index);
        self.by_flow.remove(&g.flow);
        if g.next != index {
            self.get(g.prev).next = g.next;
            self.get(g.next).prev = g.prev;
            if self.first == index {
                self.first = g.next;
            }
        }
    }
}
impl Fair {
    pub(super) fn append(
        &mut self,
        name: &str,
        source: &'static str,
        group: u64,
        id: u64,
        nodes: &mut Nodes,
    ) -> (usize, Links) {
        let fresh = Line {
            first: id,
            last: id,
        };
        let mut scope = None;
        match &mut self.0 {
            Roster::Empty => {
                self.0 = Roster::One(
                    Flow {
                        scope: Arc::from(name),
                        source,
                        group,
                    },
                    fresh,
                );
                return (0, Links::default());
            }
            Roster::One(flow, line) => {
                if flow.scope.as_ref() == name {
                    if flow.source == source && flow.group == group {
                        return (0, line.append(id, nodes));
                    }
                    scope = Some(flow.scope.clone());
                }
                // The existing waiter handles already refer to index zero.
                let mut ring = Box::<Ring>::default();
                let first = ring.insert(flow.clone(), *line);
                debug_assert_eq!(first, 0);
                self.0 = Roster::Many(ring);
            }
            Roster::Many(ring) => {
                let first = ring.first;
                let front = ring.get(first);
                if front.flow.scope.as_ref() == name {
                    if front.flow.source == source && front.flow.group == group {
                        return (first, front.line.append(id, nodes));
                    }
                    scope = Some(front.flow.scope.clone());
                }
                let last = front.prev;
                let tail = ring.get(last);
                if tail.flow.group == group
                    && tail.flow.source == source
                    && tail.flow.scope.as_ref() == name
                {
                    return (last, tail.line.append(id, nodes));
                }
            }
        }
        let Roster::Many(ring) = &mut self.0 else {
            unreachable!()
        };
        let flow = Flow {
            scope: scope.unwrap_or_else(|| Arc::from(name)),
            source,
            group,
        };
        if let Some(&index) = ring.by_flow.get(&flow) {
            (index, ring.get(index).line.append(id, nodes))
        } else {
            (ring.insert(flow, fresh), Links::default())
        }
    }
    pub(super) fn take(&mut self, nodes: &mut Nodes) -> u64 {
        let (index, id) = match &mut self.0 {
            Roster::Empty => unreachable!("no queued flow"),
            Roster::One(_, line) => (0, line.first),
            Roster::Many(ring) => (ring.first, ring.get(ring.first).line.first),
        };
        let links = nodes.get_mut(&id).expect("live head").links;
        self.unlink(index, links, true, nodes);
        id
    }
    pub(super) fn unlink(&mut self, index: usize, links: Links, granted: bool, nodes: &mut Nodes) {
        match &mut self.0 {
            Roster::Empty => unreachable!("no queued flow"),
            Roster::One(_, line) => {
                debug_assert_eq!(index, 0);
                line.unlink(links, nodes);
                if line.first == 0 {
                    self.0 = Roster::Empty;
                }
            }
            Roster::Many(ring) => {
                let group = ring.get(index);
                group.line.unlink(links, nodes);
                if group.line.first == 0 {
                    ring.remove(index);
                    if ring.by_flow.is_empty() {
                        self.0 = Roster::Empty;
                    }
                } else if granted {
                    // Removing a cancelled node never spends a turn.
                    ring.first = group.next;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Fair, Nodes, Roster};
    use crate::scheduling::service::{Admission, Node};
    use std::collections::{BTreeMap, VecDeque};

    // Deliberately slow independent model: one deque of deques, including
    // linear deletion at arbitrary positions. Compare every handoff while
    // the optimized queue repeatedly recycles both group and waiter slots.
    #[test]
    fn rotation_and_arbitrary_cancellation_follow_a_fifo_oracle() {
        type Queue = ((usize, usize, u64), VecDeque<u64>);
        let mut seed = 0x61d0_158b_e3e7_09ba_u64;
        let mut rand = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as usize % n
        };
        let mut nodes = Nodes::default();
        let mut fair = Fair::default();
        let mut lines = BTreeMap::new();
        let mut oracle: VecDeque<Queue> = VecDeque::new();
        for groups in [1, 2, 3, 7, 64, 1024] {
            let mut submitted = 0u64;
            while submitted < 10_000 || !oracle.is_empty() {
                let action = rand(100);
                if submitted < 10_000 && (oracle.is_empty() || (action < 51 && lines.len() < 512)) {
                    let key = if groups == 1 {
                        (0, 0, 0)
                    } else {
                        (rand(2), rand(2), rand(groups) as u64)
                    };
                    submitted += 1;
                    let id = nodes.next();
                    let (line, links) = fair.append(
                        ["one", "two"][key.0],
                        ["a", "b"][key.1],
                        key.2,
                        id,
                        &mut nodes,
                    );
                    nodes.insert(
                        id,
                        Node {
                            #[cfg(feature = "queue-metrics")]
                            enqueued: std::time::Instant::now(),
                            links,
                            bytes: 0,
                            waker: None,
                            admission: Admission::Queued(None),
                        },
                    );
                    assert!(lines.insert(id, line).is_none());
                    if let Some((_, list)) = oracle.iter_mut().find(|(k, _)| *k == key) {
                        list.push_back(id);
                    } else {
                        oracle.push_back((key, VecDeque::from([id])));
                    }
                } else if action < 75 {
                    let i = rand(oracle.len());
                    let j = rand(oracle[i].1.len());
                    let id = oracle[i].1.remove(j).unwrap();
                    if oracle[i].1.is_empty() {
                        oracle.remove(i);
                    }
                    let node = nodes.remove(&id).unwrap();
                    fair.unlink(lines.remove(&id).unwrap(), node.links, false, &mut nodes);
                } else {
                    let (key, mut pending) = oracle.pop_front().unwrap();
                    let id = pending.pop_front().unwrap();
                    if !pending.is_empty() {
                        oracle.push_back((key, pending));
                    }
                    assert_eq!(fair.take(&mut nodes), id);
                    lines.remove(&id).unwrap();
                    nodes.remove(&id).unwrap();
                }
            }
            assert!(lines.is_empty() && matches!(fair.0, Roster::Empty));
        }
    }
}
