//! Isolated control-path costs. No sessions, I/O, sleeps or simulated CPU.
//! Run with routing_cost.sh. All variants use the same input at each size.
#![allow(dead_code)]
#[path = "../../src/scheduling/levels.rs"]
mod levels;

use aios_kernel::transport::{DispatchQueue, RequestQueue};
use levels::Selector;
use std::hint::black_box;
use std::num::NonZeroUsize;
use std::time::Instant;

fn n(v: usize) -> NonZeroUsize {
    NonZeroUsize::new(v).unwrap()
}
fn measure<F: FnMut()>(f: &mut F, repeats: usize, group: usize) -> f64 {
    let start = Instant::now();
    for _ in 0..repeats {
        f();
    }
    start.elapsed().as_nanos() as f64 / (repeats * group) as f64
}

fn compare(
    name: &str,
    size: usize,
    reps: usize,
    batch: usize,
    mut baseline: impl FnMut(),
    mut new: impl FnMut(),
) {
    let mut pairs = Vec::new();
    for i in 0..10 {
        let mut a = || measure(&mut baseline, reps, batch);
        let mut b = || measure(&mut new, reps, batch);
        let (x, y) = if i % 2 == 0 {
            (a(), b())
        } else {
            let y = b();
            (a(), y)
        };
        if i > 0 {
            pairs.push((x, y));
        }
    }
    let median = |mut values: Vec<f64>| {
        values.sort_by(f64::total_cmp);
        values[values.len() / 2]
    };
    let a = median(pairs.iter().map(|p| p.0).collect());
    let b = median(pairs.iter().map(|p| p.1).collect());
    let ab = median(pairs.iter().map(|p| p.0 / p.1).collect());
    println!("{name},{size},{a:.2},{b:.2},{ab:.3}");
}

fn main() {
    println!("operation,size,old_ns_per_op,new_ns_per_op,median_paired_old_over_new");
    for limit in [1, 4] {
        for r in [2, 4, 8, 16, 64, 256, 1024] {
            let mut x = vec![0usize; r];
            let mut y = x.clone();
            let mut levels = Selector::new(&y, black_box(limit));
            let mut left = vec![0usize; r];
            let mut right = left.clone();
            // Both algorithms fill exactly one wave, then return all permits in
            // reverse order. Include the maintenance costs at both ends.
            compare(
                if limit == 1 {
                    "serial_assign_return"
                } else {
                    "multiplex_assign_return"
                },
                r,
                32768 / r,
                r,
                || {
                    for item in &mut left {
                        let (i, v) = black_box(&mut x)
                            .iter_mut()
                            .enumerate()
                            .min_by_key(|(_, v)| **v)
                            .unwrap();
                        *v += 1;
                        *item = black_box(i);
                    }
                    for &i in left.iter().rev() {
                        x[i] -= 1;
                    }
                    black_box(&x);
                },
                || {
                    for item in &mut right {
                        let i = black_box(&levels).least(&y).unwrap();
                        y[i] += 1;
                        levels.changed(&y, i, true);
                        *item = black_box(i);
                    }
                    for &i in right.iter().rev() {
                        y[i] -= 1;
                        levels.changed(&y, i, false);
                    }
                    black_box(&y);
                },
            );
            assert_eq!(x, y);
        }
    }
    for r in [1, 4, 16, 64, 256, 1024] {
        let mut old = RequestQueue::new(r, r);
        let mut new = DispatchQueue::balanced(n(4), r, r);
        let mut available = vec![false; r];
        available[r - 1] = true;
        for (i, &enabled) in available.iter().enumerate() {
            old.try_push(i, 1, i).unwrap();
            new.try_push(i, n(1), enabled, 1, i).unwrap();
        }
        assert_eq!(old.next_eligible(|&i| available[i]), new.next_ready());
        // Readiness notification already happened. Isolate a lock-holder's
        // next-waiter lookup. Old predicate gets a cheap direct array index.
        compare(
            "lookup_last_ready",
            r,
            25000,
            1,
            || {
                black_box(black_box(&old).next_eligible(|&i| available[i]));
            },
            || {
                black_box(black_box(&new).next_ready());
            },
        );
        // Charge both sides for the entire transition as well as lookup.
        // Only the last destination alternates between busy and available.
        // After each grant it again has one new pending item and no slot.
        let last = r - 1;
        new.set_ready(&last, false);
        available[last] = false;
        compare(
            "last_release_peek_grant_requeue",
            r,
            8192,
            1,
            || {
                black_box(&mut available)[last] = true;
                let k = *black_box(&old).next_eligible(|&i| available[i]).unwrap();
                let i = old.take(&k).unwrap();
                black_box(&mut available)[k] = false;
                old.try_push(k, 1, i).unwrap();
            },
            || {
                new.set_ready(&last, true);
                let k = *black_box(&new).next_ready().unwrap();
                let i = new.take_ready().unwrap();
                new.try_push(k, n(1), false, 1, i).unwrap();
            },
        );
        assert_eq!((old.waiting(), new.waiting()), (r, r));
        assert!(old.next_eligible(|&i| available[i]).is_none());
        assert!(new.next_ready().is_none());
    }
    for depth in [1, 32, 1000, 4096] {
        for cancel in [false, true] {
            let mut old = RequestQueue::new(depth, depth);
            let mut new = DispatchQueue::balanced(n(4), depth, depth);
            let mut ids = Vec::with_capacity(depth);
            compare(
                if cancel {
                    "push_withdraw_reverse"
                } else {
                    "push_take"
                },
                depth,
                (16384 / depth).max(2),
                depth,
                || {
                    for i in 0..depth {
                        old.try_push(0, 1, i).unwrap();
                    }
                    for id in (0..depth).rev() {
                        let x = if cancel {
                            old.withdraw(&0, |&i| i == id)
                        } else {
                            old.take(&0)
                        };
                        black_box(x.unwrap());
                    }
                },
                || {
                    ids.clear();
                    for i in 0..depth {
                        ids.push(new.try_push(0, n(1), true, 1, i).unwrap());
                    }
                    for &id in ids.iter().rev() {
                        let x = if cancel {
                            new.withdraw(&0, id)
                        } else {
                            new.take_ready()
                        };
                        black_box(x.unwrap());
                    }
                },
            );
            assert_eq!((old.waiting(), new.waiting()), (0, 0));
        }
    }
}
