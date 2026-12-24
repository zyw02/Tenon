#![cfg(feature = "transport")]
//! Unit-time waves exercise the actual queues, not a replica of their policy.
use aios_kernel::transport::{DispatchQueue, RequestQueue};
use std::num::NonZeroUsize;

fn n(x: usize) -> NonZeroUsize {
    NonZeroUsize::new(x).unwrap()
}

fn waves(work: &[usize], caps: &[usize], width: usize) -> usize {
    let total = work.iter().sum();
    let mut q = DispatchQueue::new(n(width), total, total);
    for (key, &count) in work.iter().enumerate() {
        for id in 0..count {
            q.try_push(key, n(caps[key]), true, 1, (key, id)).unwrap();
        }
    }
    let mut wave = 0;
    let mut next = vec![0; work.len()];
    let mut occupied = vec![0; work.len()];
    while q.waiting() > 0 {
        let mut issued = 0;
        for _ in 0..width {
            let Some(&ticket) = q.next_ready() else {
                break;
            };
            let (key, id) = q.take_ready().unwrap();
            assert_eq!((key, id), ticket);
            assert_eq!(id, next[key]);
            next[key] += 1;
            occupied[key] += 1;
            assert!(occupied[key] <= caps[key]);
            if occupied[key] == caps[key] {
                q.set_ready(&key, false);
            }
            issued += 1;
        }
        assert!(issued > 0);
        for (key, count) in occupied.iter_mut().enumerate() {
            if *count == caps[key] {
                q.set_ready(&key, true);
            }
            *count = 0;
        }
        wave += 1;
    }
    assert_eq!(next, work);
    assert_eq!(q.queued_bytes(), 0);
    assert!(q.next_ready().is_none());
    wave
}

#[test]
fn fair_grants_preserve_the_exact_lower_bound_across_small_batches() {
    let mut cases = 0;
    for width in 1..=4 {
        for a in 1..=2 {
            for b in 1..=2 {
                for c in 1..=2 {
                    let caps = [a, b, c];
                    for x in 0..=4 {
                        for y in 0..=4 {
                            for z in 0..=4 {
                                let work = [x, y, z];
                                let host = work.iter().sum::<usize>().div_ceil(width);
                                let lower = work
                                    .iter()
                                    .zip(caps)
                                    .map(|(&count, cap)| count.div_ceil(cap))
                                    .fold(host, usize::max);
                                assert_eq!(
                                    waves(&work, &caps, width),
                                    lower,
                                    "{work:?} {caps:?} {width}"
                                );
                                cases += 1;
                            }
                        }
                    }
                }
            }
        }
    }
    assert_eq!(cases, 4000);
}

#[test]
fn one_serial_target_cannot_be_left_alone_at_the_end_of_a_frozen_batch() {
    let mut work = [50; 16];
    work[0] = 250;
    // Original production turn order, same FIFO input and worker capacity.
    let mut old = RequestQueue::new(1000, 1000);
    for (key, &count) in work.iter().enumerate() {
        for _ in 0..count {
            old.try_push(key, 1, key).unwrap();
        }
    }
    let mut rr = 0;
    let mut rest = Vec::new();
    while old.waiting() > 0 {
        let mut occupied = [false; 16];
        for _ in 0..4 {
            let Some(&key) = old.next_eligible(|&i| !occupied[i]) else {
                break;
            };
            assert_eq!(old.take(&key), Some(key));
            if key != 0 {
                rest.push(rr + 1);
            }
            occupied[key] = true;
        }
        rr += 1;
    }
    assert_eq!(rr, 400);
    assert_eq!(rest[712], 191);
    assert_eq!(rest[749], 200);
    assert_eq!(waves(&work, &[1; 16], 4), 250);
    // The outcome must not depend on putting the largest queue first.
    work.rotate_right(7);
    assert_eq!(waves(&work, &[1; 16], 4), 250);
}

#[test]
fn a_new_target_gets_a_turn_even_when_busy_targets_are_replenished_forever() {
    let mut q = DispatchQueue::new(n(4), 256, 256);
    for _ in 0..100 {
        q.try_push(1, n(1), true, 1, 1).unwrap();
    }
    assert_eq!(q.take_ready(), Some(1));
    q.try_push(2, n(1), true, 1, 2).unwrap();
    for _ in 0..3 {
        // Many eligibility checks do not consume a fair grant.
        for _ in 0..8 {
            assert_eq!(q.next_ready(), Some(&1));
        }
        assert_eq!(q.take_ready(), Some(1));
        q.try_push(1, n(1), true, 1, 1).unwrap();
    }
    assert_eq!(q.take_ready(), Some(2));
}

#[test]
fn readiness_and_arbitrary_cancellations_leave_no_stale_priority_entries() {
    let mut q = DispatchQueue::new(n(4), 6, 12);
    let mut ids = Vec::new();
    for i in 0..5 {
        ids.push(q.try_push(0, n(1), false, 2, i).unwrap());
    }
    assert_eq!(q.try_push(0, n(2), false, 1, 9), Err(9));
    assert_eq!(q.try_push(1, n(1), true, usize::MAX, 9), Err(9));
    assert!(q.next_ready().is_none());
    q.try_push(1, n(2), true, 2, 12).unwrap();
    assert_eq!(q.take_ready(), Some(12));
    assert!(q.next_ready().is_none());
    q.set_ready(&0, true);
    assert_eq!(q.withdraw(&1, ids[2]), None);
    assert_eq!(q.withdraw(&0, ids[2]), Some(2));
    assert_eq!(q.withdraw(&0, ids[2]), None);
    assert_eq!(q.withdraw(&0, ids[0]), Some(0));
    assert_eq!(q.queued_bytes(), 6);
    for i in [1, 3, 4] {
        assert_eq!(q.take_ready(), Some(i));
    }
    assert_eq!((q.waiting(), q.queued_bytes()), (0, 0));
    q.set_ready(&0, true);
    assert!(q.next_ready().is_none());
    for (i, id) in ids.iter_mut().enumerate().take(3) {
        *id = q.try_push(0, n(1), true, 1, i).unwrap();
    }
    for &ticket in &ids[..3] {
        q.withdraw(&0, ticket).unwrap();
    }
    q.try_push(1, n(2), true, 1, 33).unwrap();
    q.try_push(2, n(2), true, 1, 44).unwrap();
    assert_eq!(q.take_ready(), Some(33));
    assert_eq!(q.take_ready(), Some(44));
    assert!(q.take_ready().is_none());
}

#[test]
fn reused_cells_and_replaced_workers_reject_stale_tickets() {
    let mut original = DispatchQueue::balanced(n(2), 4, 4);
    let old = original.try_push(1, n(1), true, 1, 3).unwrap();
    let mut other = DispatchQueue::balanced(n(2), 4, 4);
    other.try_push(1, n(1), true, 1, 4).unwrap();
    assert!(other.withdraw(&1, old).is_none());
    assert_eq!(other.take_ready(), Some(4));
    original.try_push(1, n(1), true, 1, 5).unwrap();
    assert_eq!(original.withdraw(&1, old), Some(3));
    let fresh = original.try_push(1, n(1), true, 1, 6).unwrap();
    assert!(original.withdraw(&1, old).is_none());
    assert_eq!(original.withdraw(&1, fresh), Some(6));
    assert_eq!(original.take_ready(), Some(5));
    original.try_push(1, n(1), true, 1, 7).unwrap();
    assert!(original.withdraw(&1, old).is_none());
    assert_eq!(original.take_ready(), Some(7));
    assert_eq!(original.queued_bytes(), 0);
}

#[test]
fn busy_destinations_and_new_arrivals_do_not_interrupt_a_grant_window() {
    let mut q = DispatchQueue::balanced(n(2), 8, 8);
    for k in [0, 0, 1, 2] {
        q.try_push(k, n(1), true, 1, k).unwrap();
    }
    assert_eq!(q.take_ready(), Some(1));
    q.try_push(3, n(1), true, 1, 3).unwrap();
    assert_eq!(q.take_ready(), Some(2));
    for blocked in [true, false] {
        let mut q = DispatchQueue::balanced(n(4), 101, 101);
        for i in 0..4 {
            q.try_push(i, n(1), !blocked || i != 2, 1, i).unwrap();
        }
        for _ in 0..92 {
            q.try_push(3, n(1), true, 1, 3).unwrap();
        }
        assert_eq!(q.take_ready(), Some(0));
        if !blocked {
            q.try_push(2, n(1), true, 1, 2).unwrap();
        }
        assert_eq!(q.take_ready(), Some(3));
    }
}

#[test]
fn a_busy_leader_has_demand_but_no_grant_until_it_is_ready() {
    // The two small targets can both finish in the first window. Failing
    // to count the busy one when the window opens would spend their second
    // slot on it the moment it becomes ready.
    let mut early = DispatchQueue::balanced(n(2), 4, 4);
    for k in [0, 0, 1, 2] {
        early.try_push(k, n(1), k != 0, 1, k).unwrap();
    }
    assert_eq!(early.take_ready(), Some(1));
    early.set_ready(&0, true);
    assert_eq!(early.take_ready(), Some(2));
    assert_eq!(early.take_ready(), Some(0));
    let mut q = DispatchQueue::balanced(n(2), 7, 7);
    for i in 0..3 {
        q.try_push(i, n(1), true, 1, i).unwrap();
    }
    let ids: Vec<_> = (0..4)
        .map(|_| q.try_push(3, n(1), false, 1, 3).unwrap())
        .collect();
    assert_eq!(q.take_ready(), Some(0));
    assert_eq!(q.next_ready(), Some(&1));
    q.set_ready(&3, true);
    assert_eq!(q.take_ready(), Some(3));
    // The first wave has already consumed the entire hot prefix.
    assert_eq!(q.take_ready(), Some(1));
    assert_eq!(q.next_ready(), Some(&2));
    q.set_ready(&3, false);
    for &id in &ids[1..] {
        assert_eq!(q.withdraw(&3, id), Some(3));
    }
    q.try_push(3, n(2), true, 1, 33).unwrap();
    for k in [2, 33] {
        assert_eq!(q.take_ready(), Some(k));
    }
    assert_eq!(q.queued_bytes(), 0);
}

#[test]
fn sustained_arrivals_do_not_restart_proportional_rounding_or_starve_small_targets() {
    let mut q = DispatchQueue::balanced(n(4), 1001, 1001);
    for i in 0..1000 {
        let k = if i >= 800 { 0 } else { i % 16 };
        q.try_push(k, n(1), true, 1, k).unwrap();
    }
    let mut grants = [0usize; 16];
    for wave in 1..=231 {
        let mut used = [false; 16];
        for _ in 0..4 {
            let &k = q.next_ready().unwrap();
            assert!(!used[k]);
            assert_eq!(q.take_ready(), Some(k));
            grants[k] += 1;
            used[k] = true;
            q.set_ready(&k, false);
            // Always replenish, including a second arrival immediately cancelled.
            q.try_push(k, n(1), false, 1, k).unwrap();
            let t = q.try_push(k, n(1), false, 1, 99).unwrap();
            assert_eq!(q.withdraw(&k, t), Some(99));
        }
        for (k, occupied) in used.iter().enumerate() {
            if *occupied {
                q.set_ready(&k, true);
            }
        }
        assert_eq!((q.waiting(), q.queued_bytes()), (1000, 1000));
        assert_eq!(grants[0], (wave * 174usize).div_ceil(231), "{wave}");
    }
    assert_eq!(grants[0], 174);
    assert_eq!(grants[1..], [50; 15]);
}

#[test]
fn a_single_worker_and_no_local_pressure_both_retain_fair_order() {
    for width in [1, 2] {
        let mut q = DispatchQueue::new(n(width), 12, 12);
        for _ in 0..10 {
            q.try_push(1, n(width), true, 1, 1).unwrap();
        }
        q.try_push(2, n(width), true, 1, 2).unwrap();
        q.try_push(3, n(width), true, 1, 3).unwrap();
        assert_eq!(q.take_ready(), Some(1));
        assert_eq!(q.take_ready(), Some(2));
        assert_eq!(q.take_ready(), Some(3));
    }
}

#[test]
fn mixed_promotion_demotion_return_and_withdrawal_match_a_scanning_reference() {
    use std::collections::VecDeque;
    const GROUPS: usize = 8;
    const WIDTH: usize = 4;
    let mut q = DispatchQueue::new(n(WIDTH), 128, 256);
    let mut turns: VecDeque<usize> = VecDeque::new();
    let mut slots: Vec<VecDeque<(usize, aios_kernel::transport::QueueTicket)>> =
        (0..GROUPS).map(|_| VecDeque::new()).collect();
    let mut free = [true; GROUPS];
    let caps = [1, 2, 4, 3, 1, 2, 1, 1];
    let mut phase = 0;
    let mut x = 61u64;
    let mut removed = None;
    for id in 0..14000 {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
        let i = (x >> 32) as usize % GROUPS;
        let total: usize = slots.iter().map(VecDeque::len).sum();
        assert_eq!(q.waiting(), total);
        assert_eq!(q.queued_bytes(), total * 2);
        assert_eq!(q.iter().count(), total);
        // A simple scan recomputes every deadline from scratch.
        let mut selected = None;
        let mut highest = 0;
        for &k in &turns {
            if !free[k] {
                continue;
            }
            let rank = slots[k].len().div_ceil(caps[k]);
            if selected.is_none()
                || phase != 0 && rank > 1 && rank > highest && rank * WIDTH >= total
            {
                selected = Some(k);
                highest = rank;
            }
        }
        let expected = selected.map(|k| slots[k].front().unwrap().0);
        assert_eq!(q.next_ready().copied(), expected);
        match x % 11 {
            0 | 1 => {
                free[i] = !free[i];
                q.set_ready(&i, free[i]);
            }
            2..=5 if total < 128 => {
                let t = q.try_push(i, n(caps[i]), free[i], 2, id).unwrap();
                if slots[i].is_empty() {
                    turns.push_back(i);
                }
                slots[i].push_back((id, t));
                if let Some((k, stale)) = removed {
                    assert_eq!(q.withdraw(&k, stale), None);
                }
            }
            6 | 7 if !slots[i].is_empty() => {
                let at = (x >> 24) as usize % slots[i].len();
                let (old, t) = slots[i].remove(at).unwrap();
                assert_eq!(q.withdraw(&((i + 1) % GROUPS), t), None);
                assert_eq!(q.withdraw(&i, t), Some(old));
                if slots[i].is_empty() {
                    turns.retain(|&k| k != i);
                }
                removed = Some((i, t));
            }
            _ => {
                assert_eq!(q.take_ready(), expected);
                if let Some(k) = selected {
                    slots[k].pop_front();
                    turns.retain(|&i| i != k);
                    if !slots[k].is_empty() {
                        turns.push_back(k);
                    }
                    phase = (phase + 1) % WIDTH;
                }
            }
        }
        if turns.is_empty() {
            phase = 0;
        }
    }
}

#[test]
fn two_completion_objectives_have_different_optimal_schedules() {
    for hot in 0..16 {
        for balanced in [false, true] {
            let mut q = if balanced {
                DispatchQueue::balanced(n(4), 1000, 1000)
            } else {
                DispatchQueue::new(n(4), 1000, 1000)
            };
            for i in 0..1000 {
                let key = if i >= 800 { hot } else { i % 16 };
                q.try_push(key, n(1), true, 1, key).unwrap();
            }
            let mut rest = Vec::new();
            let mut t = 0;
            while q.waiting() > 0 {
                t += 1;
                let mut used = [false; 16];
                for _ in 0..4 {
                    let Some(&k) = q.next_ready() else {
                        break;
                    };
                    assert!(!used[k]);
                    assert_eq!(q.take_ready(), Some(k));
                    used[k] = true;
                    q.set_ready(&k, false);
                    if k != hot {
                        rest.push(t);
                    }
                }
                for (k, b) in used.into_iter().enumerate() {
                    if b {
                        q.set_ready(&k, true);
                    }
                }
                assert!(t <= 1000);
            }
            assert_eq!(rest.len(), 750);
            let observed = (t, rest[712], rest[749]);
            assert_eq!(
                observed,
                if balanced {
                    (307, 220, 231)
                } else {
                    (250, 238, 250)
                },
                "hot={hot}"
            );
        }
    }
}

fn balanced_finish(
    work: [usize; 3],
    limits: [usize; 3],
    width: usize,
    at: usize,
) -> (usize, usize) {
    let mut q = DispatchQueue::balanced(n(width), 64, 64);
    let mut order = vec![1, 2];
    order.insert(at, 0);
    for key in order {
        for _ in 0..work[key] {
            q.try_push(key, n(limits[key]), true, 1, key).unwrap();
        }
    }
    let mut last = [0; 3];
    let mut t = 0;
    while q.waiting() > 0 {
        t += 1;
        let mut used = [0; 3];
        for _ in 0..width {
            let Some(&key) = q.next_ready() else { break };
            assert_eq!(q.take_ready(), Some(key));
            used[key] += 1;
            assert!(used[key] <= limits[key]);
            if used[key] == limits[key] {
                q.set_ready(&key, false);
            }
            last[key] = t;
        }
        assert!(used.iter().sum::<usize>() > 0);
        for key in 0..3 {
            q.set_ready(&key, true);
        }
    }
    (t, last[1].max(last[2]))
}

#[test]
fn remaining_local_deadlines_and_the_hot_tail_must_both_be_respected() {
    // Unconstrained proportional service would leave the third lane late.
    assert_eq!(balanced_finish([3, 1, 2], [1; 3], 2, 0), (4, 2));
    // The fair turn must consider only the early prefix of the hot lane.
    assert_eq!(balanced_finish([7, 2, 3], [1; 3], 2, 0), (9, 3));
    assert_eq!(balanced_finish([2, 1, 1], [1; 3], 2, 0), (3, 1));
}

#[test]
fn a_repeated_change_cannot_renew_a_deferred_turn() {
    let mut q = DispatchQueue::balanced(n(2), 16, 16);
    for k in [0, 0, 1, 2] {
        q.try_push(k, n(1), true, 1, k).unwrap();
    }
    assert_eq!(q.take_ready(), Some(1));
    assert_eq!(q.take_ready(), Some(2));
    for k in [1, 2] {
        q.try_push(k, n(1), true, 1, k).unwrap();
    }
    assert_eq!(q.next_ready(), Some(&0));
    assert_eq!(q.take_ready(), Some(0));
}

#[test]
fn actual_balanced_grants_meet_the_minimax_bound_for_all_small_dominant_batches() {
    let mut cases = 0usize;
    for width in 2usize..=4 {
        for mask in 0..8 {
            let cap = [mask % 2 + 1, mask / 2 % 2 + 1, mask / 4 + 1];
            for id in 0usize..1000 {
                let work = [id % 10 + 1, id / 10 % 10 + 1, id / 100 + 1];
                let a = work[0].div_ceil(cap[0]);
                let second = work[1].div_ceil(cap[1]).max(work[2].div_ceil(cap[2]));
                let n = work.iter().sum::<usize>();
                if cap[0] >= width || a <= second || a < n.div_ceil(width) {
                    continue;
                }
                let b = second.max((n - work[0]).div_ceil(width));
                // Independent lower bound: enumerate both deadlines. No
                // crossover expression or per-turn algorithm in this oracle.
                let mut best = usize::MAX;
                for t in a..=n {
                    for l in b..=t {
                        if n <= t * cap[0] + l * (width - cap[0]) {
                            best = best.min((t * b).max(l * a));
                        }
                    }
                }
                for at in 0..3 {
                    let (t, l) = balanced_finish(work, cap, width, at);
                    assert_eq!(
                        (t * b).max(l * a),
                        best,
                        "{work:?} {cap:?} width={width} order={at} got {t}, {l}"
                    );
                    cases += 1;
                }
            }
        }
    }
    assert_eq!(cases, 4648 * 3);
}

#[test]
fn a_continuous_capacity_feasible_stream_never_loses_more_than_one_wave() {
    let mut q = DispatchQueue::balanced(n(4), 1000, 1000);
    let mut pending = [50usize; 16];
    pending[0] = 250;
    for (target, &requests) in pending.iter().enumerate() {
        for _ in 0..requests {
            q.try_push(target, n(1), true, 1, target).unwrap();
        }
    }
    let mut max_work = 250;
    for wave in 0..1000 {
        // Every incoming set fits both the host and the serial destinations.
        // The first target receives one new job after *every* wave.
        let mut used = [false; 16];
        for _ in 0..4 {
            let target = q.take_ready().unwrap();
            assert!(!used[target]);
            used[target] = true;
            pending[target] -= 1;
            q.set_ready(&target, false);
        }
        for (i, busy) in used.into_iter().enumerate() {
            if busy {
                q.set_ready(&i, true);
            }
        }
        let start = (wave % 5) * 3;
        for target in [0, start + 1, start + 2, start + 3] {
            q.try_push(target, n(1), true, 1, target).unwrap();
            pending[target] += 1;
        }
        assert_eq!(q.waiting(), 1000);
        let work = *pending.iter().max().unwrap();
        max_work = max_work.max(work);
        assert!(work <= 251, "wave {}: {:?}", wave + 1, pending);
    }
    assert_eq!(max_work, 251);
}

#[test]
fn tied_serial_bottlenecks_receive_their_mandatory_grants() {
    let mut q = DispatchQueue::balanced(n(4), 1000, 1000);
    // Two equal bottlenecks, crowded out by ten light targets under rotation.
    let mut work = [50; 12];
    work[10..].fill(250);
    for (k, &count) in work.iter().enumerate() {
        for _ in 0..count {
            q.try_push(k, n(1), true, 1, k).unwrap();
        }
    }
    for wave in 1..=250 {
        let mut used = [false; 12];
        for _ in 0..4 {
            let k = q.take_ready().unwrap();
            assert!(!used[k]);
            used[k] = true;
            q.set_ready(&k, false);
        }
        assert!(used[10] && used[11], "{wave}");
        for (k, busy) in used.into_iter().enumerate() {
            if busy {
                q.set_ready(&k, true);
            }
        }
    }
    assert_eq!(q.waiting(), 0);
}

#[test]
fn completion_percentile_cuts_are_attainable_for_the_same_frozen_input() {
    // The 713th of 750 light jobs defines P95. For an overall finish T,
    // 250+713 <= T+3*p. Use consecutive FIFO prefixes to show attainability.
    // This is an offline certificate, not a lookahead feature of the worker.
    let caps = [1; 16];
    for (p95, overall, hot_prefix) in [(191, 390, 51), (219, 306, 163), (238, 250, 238)] {
        let light = 4 * p95 - hot_prefix;
        let mut first = [0; 16];
        let mut last = [0; 16];
        first[0] = hot_prefix;
        last[0] = 250 - hot_prefix;
        for i in 1..16 {
            first[i] = light / 15 + usize::from(i <= light % 15);
            last[i] = 50 - first[i];
        }
        assert!(light >= 713);
        assert!(overall + 3 * (p95 - 1) < 963);
        assert_eq!(waves(&first, &caps, 4), p95);
        assert_eq!(p95 + waves(&last, &caps, 4), overall);
        if p95 == 219 {
            // Also preserve the two minimax deadlines L=231 and T=307.
            // Complete the 37 light suffixes and 11 more hot jobs in 12
            // waves, then the remaining 76 hot jobs in 76 waves.
            last[0] = 11;
            let l = p95 + waves(&last, &caps, 4);
            let mut tail = [0; 16];
            tail[0] = 250 - first[0] - last[0];
            assert_eq!((l, l + waves(&tail, &caps, 4)), (231, 307));
        }
    }
}
