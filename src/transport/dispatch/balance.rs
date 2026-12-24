//! Minimize the worse of two relative completion times. The arithmetic
//! computes exact integer deadlines for equal-duration waves. Live dispatch
//! uses those deadlines as pacing targets, never as a reason to idle.
use super::Contended;
use std::cmp::Reverse;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
struct Deadlines {
    all: usize,
    rest: usize,
    early: usize,
}

// t >= a, l >= b, c*t + (g-c)*l >= n. For fixed l choose the smallest
// legal t. Below the real crossing the score is nonincreasing. Above it,
// rounding t up can add less than b to the score, whereas each extra step
// in l costs a >= b. Therefore floor and ceil suffice. Use wide integers:
// c*a + (g-c)*b <= g*a, so even the sum fits a double-width word.
fn deadlines(total: usize, others: usize, width: usize, local: usize, second: usize) -> Deadlines {
    let (n, m, g, c) = (total as u128, others as u128, width as u128, local as u128);
    debug_assert!(n > m && m > 0 && c > 0 && c < g);
    let b = m.div_ceil(g).max(second as u128);
    let a = n.div_ceil(g).max((n - m).div_ceil(c)).max(b);
    let divisor = c * a + (g - c) * b;
    let evaluate = |l: u128| {
        let l = l.clamp(b, a);
        let t = a.max(n.saturating_sub((g - c) * l).div_ceil(c));
        ((t * b).max(l * a), t, l)
    };
    let (_, t, l) = evaluate(n * b / divisor).min(evaluate((n * b).div_ceil(divisor)));
    let k = (n - m).min(c * l).min(g * l - m);
    Deadlines {
        all: t as usize,
        rest: l as usize,
        early: k as usize,
    }
}

pub(super) struct Pace<K> {
    pub(super) hot: K,
    plan: Deadlines,
    waves: usize,
    due: usize,
    sent: usize,
    changed: bool,
    initial_fraction: u64,
    fraction: u64,
}

// Fixed-point carry for a sequence of varying rational shares. Round down
// only the fractional part of a whole epoch, not its individual grants.
// The remainder is smaller than a machine word and can be shifted safely.
fn cumulative(initial: u64, waves: usize, early: usize, rest: usize) -> (usize, u64) {
    debug_assert!(waves <= rest && rest != 0);
    let num = waves as u128 * early as u128;
    let den = rest as u128;
    let frac = (((num % den) << 64) / den) as u64;
    let (left, extra) = initial.overflowing_add(frac);
    ((num / den) as usize + usize::from(extra), left)
}

impl<K: Ord + Clone> Pace<K> {
    pub(super) fn start(index: &Contended<K>, total: usize, low: usize) -> Option<Self> {
        let width = index.ready.width.get();
        // The largest two ranks of the union are among the first two
        // entries of each disjoint set. Never require simultaneous idleness.
        let busy = index.ready.blocked.as_ref()?;
        let mut peaks = index
            .ready
            .pressure
            .iter()
            .take(2)
            .chain(busy.iter().take(2));
        let &(Reverse(mut first), _, ref initial) = peaks.next()?;
        let mut key = initial;
        let mut second = 1;
        for (Reverse(rank), _, candidate) in peaks {
            if *rank > first {
                second = first;
                first = *rank;
                key = candidate;
            } else {
                second = second.max(*rank);
            }
        }
        let lane = &index.lanes[key];
        let local = lane.width.get();
        // If the lower bound has risen since the low-water mark, the
        // earliest-finishing policy must restore slack before pacing again.
        // When there is a dominant target, 'first' is that lower bound.
        if !crate::rules::can_pace(first, second, local, width, total.div_ceil(width), low) {
            return None;
        }
        let plan = deadlines(total, total - lane.items.len, width, local, second);
        // Starting at 1 - 2^-64 yields ceil(j*k/L) for a fresh batch.
        // Carry across revisions of the same target so a stream of arrivals
        // cannot force that first upward rounding once per window.
        let initial_fraction = index
            .pace
            .as_ref()
            .filter(|old| old.hot == *key)
            .map_or(u64::MAX, |old| old.fraction);
        Some(Self {
            hot: key.clone(),
            plan,
            waves: 0,
            due: 0,
            sent: 0,
            changed: false,
            initial_fraction,
            fraction: initial_fraction,
        })
    }

    /// Treat only the first k hot requests as part of the early batch. A
    /// single destination is excluded, so each ordered lookup visits at most
    /// two keys. The true local and host budgets still control admission.
    pub(super) fn choose<'a>(&self, index: &'a Contended<K>, phase: usize, oldest: &'a K) -> &'a K {
        if index.ready.fair.len() < 2 {
            return oldest;
        }
        let other = || {
            index
                .ready
                .fair
                .iter()
                .find(|(_, key)| key != &self.hot)
                .map(|(_, key)| key)
                .expect("at least two destinations")
        };
        if phase == 0 {
            return if *oldest == self.hot && self.sent >= self.plan.early {
                other()
            } else {
                oldest
            };
        }
        let remaining = self.plan.rest - self.waves + 1;
        // The second-busiest lane may itself be on its last feasible wave.
        // Serving it after proportional pacing could miss the early deadline.
        if remaining > 1
            && let Some((Reverse(rank), _, key)) = index
                .ready
                .pressure
                .iter()
                .find(|(_, _, key)| key != &self.hot)
            && *rank >= remaining
        {
            return key;
        }
        if self.sent < self.due
            && let Some((key, lane)) = index.lanes.get_key_value(&self.hot)
            && lane.ready
        {
            return key;
        }
        other()
    }

    pub(super) fn begin_wave(&mut self) {
        self.waves += 1;
        (self.due, self.fraction) = cumulative(
            self.initial_fraction,
            self.waves,
            self.plan.early,
            self.plan.rest,
        );
    }

    pub(super) fn record(&mut self, target: &K) {
        self.sent += usize::from(*target == self.hot);
    }
    pub(super) fn invalidate(&mut self) {
        self.changed = true;
    }

    pub(super) fn refresh(&self) -> bool {
        self.changed || self.waves >= self.plan.rest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fractional_carry_matches_rational_demand_even_when_deadlines_change() {
        // 27720 is divisible by all the varying denominators below.
        let mut numerator = 0u64;
        let mut allocated = 0u64;
        let mut carry = u64::MAX;
        for i in 1..=100_000usize {
            let rest = i % 12 + 1;
            let waves = (i / 12) % rest + 1;
            let early = i * 17 % 43;
            let (grant, next) = cumulative(carry, waves, early, rest);
            carry = next;
            allocated += grant as u64;
            numerator += (waves * early * (27720 / rest)) as u64;
            assert_eq!(allocated, numerator.div_ceil(27720));
        }
        let m = usize::MAX;
        assert_eq!(cumulative(u64::MAX, m, m, m), (m, u64::MAX));
        assert_eq!(cumulative(u64::MAX, 1, 1, m).0, 1);
        assert_eq!(cumulative(0, m - 1, m - 1, m).0, m - 2);
    }
    #[test]
    fn rounding_matches_integer_search_across_host_and_target_capacities() {
        for width in 2usize..=8 {
            for local in 1..width {
                for total in 2usize..=42 {
                    for others in 1..total {
                        for second in [1, others.div_ceil(2), others] {
                            let b = others.div_ceil(width).max(second);
                            let a = total
                                .div_ceil(width)
                                .max((total - others).div_ceil(local))
                                .max(b);
                            let best = (b..=a)
                                .map(|l| {
                                    let t = a.max(
                                        total.saturating_sub((width - local) * l).div_ceil(local),
                                    );
                                    ((t * b).max(l * a), t, l)
                                })
                                .min()
                                .unwrap();
                            let d = deadlines(total, others, width, local, second);
                            assert_eq!((d.all * b).max(d.rest * a), best.0);
                            assert!(d.early + others <= width * d.rest);
                            assert!(total - others - d.early <= local * (d.all - d.rest));
                        }
                    }
                }
            }
        }
        assert_eq!(
            deadlines(1000, 750, 4, 1, 50),
            Deadlines {
                all: 307,
                rest: 231,
                early: 174
            }
        );
        let high = deadlines(
            usize::MAX,
            usize::MAX - 1,
            usize::MAX,
            usize::MAX - 1,
            usize::MAX - 1,
        );
        assert_eq!(high.rest, usize::MAX - 1);
    }
}
