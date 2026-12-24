#![cfg(feature = "transport")]
//! Compare the *same* original jobs under sustained demand. A percentile
//! over completed requests alone can hide a continually bypassed backlog.
use aios_kernel::transport::{DispatchQueue, RequestQueue};
use std::num::NonZeroUsize;

#[test]
fn both_policies_finish_four_thousand_but_not_the_same_cohort() {
    let one = NonZeroUsize::MIN;
    for balanced in [false, true] {
        let mut original = RequestQueue::<usize, (usize, bool)>::new(1000, 1000);
        let mut paced = DispatchQueue::balanced(NonZeroUsize::new(4).unwrap(), 1000, 1000);
        let mut counted = [0; 16];
        let mut first = Vec::new();
        let mut other = Vec::new();
        let mut high = 0;
        for round in 0..=1000 {
            if round != 0 {
                let mut used = [false; 16];
                for _ in 0..4 {
                    let (k, initial) = if balanced {
                        paced.take_ready().unwrap()
                    } else {
                        let &(k, _) = original.next_eligible(|&i| !used[i]).unwrap();
                        original.take(&k).unwrap()
                    };
                    assert!(!used[k]);
                    used[k] = true;
                    counted[k] -= 1;
                    if initial {
                        first.push(round);
                        if k != 0 {
                            other.push(round);
                        }
                    }
                    paced.set_ready(&k, false);
                }
                for (k, busy) in used.into_iter().enumerate() {
                    if busy {
                        paced.set_ready(&k, true);
                    }
                }
            }
            for i in 0..if round == 0 { 1000 } else { 4 } {
                let target = if round == 0 {
                    if i >= 800 { 0 } else { i % 16 }
                } else if i == 0 {
                    0
                } else {
                    (round - 1) % 5 * 3 + i
                };
                let job = (target, round == 0);
                if balanced {
                    paced.try_push(target, one, true, 1, job).unwrap();
                } else {
                    original.try_push(target, 1, job).unwrap();
                }
                counted[target] += 1;
            }
            assert_eq!(paced.waiting() + original.waiting(), 1000);
            high = high.max(counted[0]);
        }
        assert_eq!((first.len(), other.len()), (1000, 750));
        let result = (high, first[949], first[999], other[712]);
        eprintln!("balanced={balanced} (peak, p95, last, other_p95) = {result:?}");
        if balanced {
            assert_eq!(result, (251, 238, 251, 238));
        } else {
            assert_eq!(result, (994, 797, 992, 191));
        }
    }
}

#[test]
fn mixed_capacities_hold_the_rolling_bound_with_variable_refills() {
    use std::collections::VecDeque;
    const TARGETS: usize = 12;
    const INITIAL: usize = 24;
    let mut rng = 19_u64;
    let mut draw = |n: usize| {
        rng = rng.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((rng >> 32) as usize) % n
    };
    for g in 2..=7 {
        for offset in 0..TARGETS {
            let n = INITIAL * g;
            let caps = std::array::from_fn::<_, TARGETS, _>(|k| {
                NonZeroUsize::new(if k == offset { 1 } else { 1 + draw(g) }).unwrap()
            });
            let mut expected: [VecDeque<usize>; TARGETS] = std::array::from_fn(|_| VecDeque::new());
            let mut q = DispatchQueue::balanced(NonZeroUsize::new(g).unwrap(), n, n);
            let mut id = 0;
            for i in 0..n {
                let k = if i < INITIAL {
                    offset
                } else {
                    (offset + 1 + (i - INITIAL) % (TARGETS - 1)) % TARGETS
                };
                q.try_push(k, caps[k], true, 1, (k, id)).unwrap();
                expected[k].push_back(id);
                id += 1;
            }
            for wave in 0..256 {
                let mut used = [0usize; TARGETS];
                for _ in 0..g {
                    // q_i <= 25*c_i implies sum min(q_i,c_i) >= 24*g/25
                    // which rounds up to g. This case always has a full wave.
                    let &(k, ticket) = q.next_ready().unwrap();
                    assert_eq!(q.take_ready(), Some((k, ticket)));
                    assert_eq!(expected[k].pop_front(), Some(ticket));
                    used[k] += 1;
                    assert!(used[k] <= caps[k].get());
                    if used[k] == caps[k].get() {
                        q.set_ready(&k, false);
                    }
                }
                for (k, &count) in used.iter().enumerate() {
                    if count == caps[k].get() {
                        q.set_ready(&k, true);
                    }
                }
                let mut extras = [0usize; TARGETS];
                for i in 0..g {
                    // Rotate the main source of new arrivals while obeying
                    // both limits. Other arrivals can hit the same target.
                    let mut k = if i == 0 {
                        (offset + wave / 64) % TARGETS
                    } else {
                        draw(TARGETS)
                    };
                    while extras[k] == caps[k].get() {
                        k = (k + 1) % TARGETS;
                    }
                    q.try_push(k, caps[k], true, 1, (k, id)).unwrap();
                    expected[k].push_back(id);
                    extras[k] += 1;
                    id += 1;
                }
                assert_eq!((q.waiting(), q.queued_bytes()), (n, n));
                for (lane, cap) in expected.iter().zip(&caps) {
                    assert!(
                        lane.len() <= (INITIAL + 1) * cap.get(),
                        "g={g} offset={offset} wave={wave}"
                    );
                }
            }
        }
    }
}
