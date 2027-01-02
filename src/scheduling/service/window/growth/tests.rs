use super::*;

const KEY: ServiceKey = ServiceKey::unnamed(crate::ServiceId {
    name: "short",
    major: 1,
});

#[test]
fn short_cold_votes_must_cover_poll_cost_at_each_suspension() {
    // Keep real elapsed time out of this boundary test.
    let start = Instant::now() + Duration::from_secs(60);
    for (wait_us, poll_ns, eligible) in [
        (1_000, 1, false),
        (1_023, 1, false),
        (1_024, 32_000, true),
        (2_000, 62_500, true),
        (2_000, 62_501, false),
        (4_095, 127_000, true),
        (4_095, 128_000, false),
        // The existing allowance for a noisy first poll on a long wait
        // still applies, up to one eighth of the original wait.
        (4_096, 512_000, true),
        (4_096, 512_001, false),
        (4_097, 128_000, true),
        (250_001, 1, false),
    ] {
        let delay = Duration::from_micros(wait_us);
        let mut cold = Cold {
            key: KEY,
            started: start,
            delay,
            seen: 0,
            active: Duration::ZERO,
            ceiling: 1024,
        };
        assert_eq!(
            cold.record(KEY, delay, Duration::from_nanos(poll_ns), start, 4),
            eligible,
            "delay {wait_us} us, poll {poll_ns} ns"
        );
    }
}

#[test]
fn one_expensive_short_wait_stops_growth_even_after_the_memory_check() {
    use super::super::{ServicePool, ServiceSchedule};
    use crate::scheduling::WindowPolicy;

    let pool = ServicePool::new(ServiceSchedule {
        max_in_flight: 2,
        per_replica: 10,
        window: WindowPolicy::Automatic,
        backpressure: true,
        ..ServiceSchedule::default()
    });
    let start = Instant::now() + Duration::from_secs(60);
    let vote = |poll_us| {
        pool.try_cold(
            Some(KEY),
            Duration::from_millis(2),
            Duration::from_micros(poll_us),
            start,
            || 50,
        );
    };
    let _a = pool.try_enter().unwrap();
    vote(5);
    assert_eq!(pool.load().concurrency_limit, 2);
    let _b = pool.try_enter().unwrap();
    vote(5);
    assert_eq!(pool.load().concurrency_limit, 3);
    let _c = pool.try_enter().unwrap();
    vote(63);
    assert_eq!(pool.load().concurrency_limit, 3);
    assert!(pool.try_enter().is_err());
}

#[test]
fn late_single_clocks_can_preserve_only_the_matching_part_of_a_complete_wave() {
    let now = Instant::now();
    let mean = 4_000_000;
    let timer = PollProfile::SingleClock(4_000);
    let late = 6_000_000;
    for (count, matches, last, elapsed, active, width) in [
        (8, 5, timer, late, 1000, Some(5)),
        (8, 4, timer, late, 1000, Some(4)),
        (8, 3, timer, late, 1000, None),
        (7, 5, timer, late, 1000, None),
        (8, 5, timer, mean / 2, 1000, None),
        (8, 5, timer, 2 * mean, 1000, None),
        (8, 5, timer, late, 125_001, None),
        (8, 5, PollProfile::Clock, late, 1000, None),
        (8, 5, PollProfile::SingleClock(6_000), late, 1000, None),
        (8, 5, PollProfile::DelayedClock(4_000), late, 1000, None),
    ] {
        let mut ramp = Ramp::new(16, mean, now, Some(KEY), Stage::Clock);
        for i in 0..count {
            if i == count - 1 {
                ramp.record(8 - i, elapsed, active, now, last);
            } else {
                let time = if i < matches { mean } else { late };
                ramp.record(8 - i, time, 1000, now, timer);
            }
        }
        assert_eq!(ramp.missed, count - matches);
        assert_eq!(ramp.history(2).map(|h| h.width), width);
    }
}
