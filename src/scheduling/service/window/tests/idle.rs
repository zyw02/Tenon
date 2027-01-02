//! A drained service may lose its width without losing its first new wait.

use super::*;
use std::future::Future;
use std::task::{Context, Poll, Waker};

fn drained(end: Instant, configure: impl FnOnce(&mut Feedback)) -> std::sync::Arc<ServicePool> {
    let pool = cold_pool();
    let mut ramp = Ramp::new(8, 10_000_000, end, Some(KEY), Stage::Clock);
    for running in (1..=8).rev() {
        ramp.record(running, 10_000_000, 1_000, end, PollProfile::Clock);
    }
    {
        let mut state = pool.state.lock().unwrap();
        let feedback = state.feedback.as_mut().unwrap();
        feedback.ramp = Some(ramp);
        configure(feedback);
        pool.reset_feedback(feedback);
        assert_eq!(feedback.history.as_ref().unwrap().width, 8);
    }
    pool
}

fn new_wait<'a>(permit: &'a Permit<'a>) -> impl Future<Output = ()> + 'a {
    permit.inline.clock_waits.store(1, Relaxed);
    permit.inline.clock_micros.store(200_000, Relaxed);
    Permit::run(Some(permit), Some(&KEY), std::future::pending::<()>())
}

#[test]
fn expired_clock_history_counts_the_first_new_wait_once() {
    let pool = drained(Instant::now() - MAX_IDLE - Duration::from_secs(1), |_| {});
    let a = pool.try_enter().unwrap();
    let mut work = std::pin::pin!(new_wait(&a));
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(work.as_mut().poll(&mut cx), Poll::Pending);
    let _b = pool.try_enter().unwrap();
    assert_eq!(work.as_mut().poll(&mut cx), Poll::Pending);
    let evidence = {
        let state = pool.state.lock().unwrap();
        let control = state.feedback.as_ref().unwrap();
        (
            control.history.is_some(),
            control.ramp.is_some(),
            state.window,
            control.cold.as_ref().map(|c| c.seen),
        )
    };
    assert_eq!(evidence, (false, false, 2, Some(1)));
    pool.try_cold(
        Some(KEY),
        Duration::from_millis(200),
        Duration::ZERO,
        Instant::now(),
        || 1,
    );
    let result = {
        let state = pool.state.lock().unwrap();
        let ramp = state.feedback.as_ref().unwrap().ramp.as_ref();
        (state.window, ramp.map(|r| (r.target, r.mean)))
    };
    assert_eq!(result, (3, Some((4, 200_000_000))));
}

#[test]
fn only_a_first_same_service_clock_after_expiry_can_reprobe() {
    let end = Instant::now();
    let expired = end + MAX_IDLE + Duration::from_nanos(1);
    let other = ServiceKey::named(KEY.service, "other");
    for (at, key, spent, expected) in [
        (end + MAX_IDLE, Some(KEY), Duration::ZERO, Stage::Clock),
        (expired, Some(KEY), Duration::ZERO, Stage::Cold),
        (expired, None, Duration::ZERO, Stage::Stopped),
        (expired, Some(other), Duration::ZERO, Stage::Stopped),
        (
            expired,
            Some(KEY),
            MAX_CLOCK_POLL + Duration::from_nanos(1),
            Stage::Stopped,
        ),
    ] {
        let pool = drained(end, |_| {});
        let _a = pool.try_enter().unwrap();
        assert_eq!(
            pool.stage(Stage::Clock, spent, at, key),
            expected == Stage::Cold
        );
        assert_eq!(pool.ramping.load(Relaxed), expected as u8);
        assert_eq!(pool.load().concurrency_limit, 2);
    }
}

#[test]
fn crossing_the_deadline_during_a_replay_cannot_start_a_second_trial() {
    let end = Instant::now();
    let pool = drained(end, |_| {});
    let _a = pool.try_enter().unwrap();
    assert!(!pool.stage(Stage::Clock, Duration::ZERO, end + MAX_IDLE, Some(KEY)));
    let _b = pool.try_enter().unwrap();
    let expired = end + MAX_IDLE + Duration::from_nanos(1);
    assert!(!pool.stage(Stage::Clock, Duration::ZERO, expired, Some(KEY)));
    assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
    assert_eq!(pool.load().concurrency_limit, 2);
}

#[test]
fn expiration_preserves_the_previous_veto() {
    let end = Instant::now();
    let expired = end + MAX_IDLE + Duration::from_nanos(1);
    let vetoes: [fn(&mut Feedback); 3] = [
        |f| f.memory_limited = true,
        |f| f.faster_veto = true,
        |f| f.backoff = 1,
    ];
    for veto in vetoes {
        let pool = drained(end, veto);
        let _a = pool.try_enter().unwrap();
        assert!(!pool.stage(Stage::Clock, Duration::ZERO, expired, Some(KEY)));
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
    }
}

#[test]
fn a_retained_clock_wave_with_an_outlier_can_collect_fresh_evidence() {
    let end = Instant::now();
    let pool = drained(end, |f| {
        // One interrupted poll is within the retained wave's tolerance.
        // Without a retained history this wave could not retry.
        let ramp = f.ramp.as_mut().unwrap();
        ramp.record(1, 10_000_000, 400_000, end, PollProfile::Other);
        assert!(!ramp.can_retry_cold(2));
    });
    let _a = pool.try_enter().unwrap();
    let expired = end + MAX_IDLE + Duration::from_nanos(1);
    assert!(pool.stage(Stage::Clock, Duration::ZERO, expired, Some(KEY)));
    assert_eq!(pool.load().concurrency_limit, 2);
    assert_eq!(pool.ramping.load(Relaxed), Stage::Cold as u8);
}

#[test]
fn a_cancellation_before_the_first_wait_disarms_an_expired_replay() {
    let now = Instant::now();
    let pool = drained(now - MAX_IDLE - Duration::from_secs(1), |_| {});
    let a = pool.try_enter().unwrap();
    let _b = pool.try_enter().unwrap();
    drop(a);
    let _replacement = pool.try_enter().unwrap();
    assert!(!pool.stage(Stage::Clock, Duration::ZERO, now, Some(KEY)));
    assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
    assert_eq!(pool.load().concurrency_limit, 2);
}

#[test]
fn two_readers_of_the_same_expired_hint_both_need_new_waits() {
    let now = Instant::now();
    let pool = drained(now - MAX_IDLE - Duration::from_secs(1), |_| {});
    let _a = pool.try_enter().unwrap();
    let _b = pool.try_enter().unwrap();
    // Both polls already loaded the Clock hint before the first got the lock.
    for _ in 0..2 {
        assert!(pool.stage(Stage::Clock, Duration::ZERO, now, Some(KEY)));
    }
    let wait = Duration::from_millis(200);
    pool.try_cold(Some(KEY), wait, Duration::ZERO, now, || unreachable!());
    assert_eq!(pool.load().concurrency_limit, 2);
    pool.try_cold(Some(KEY), wait, Duration::ZERO, now, || 1);
    assert_eq!(pool.load().concurrency_limit, 3);
}

#[test]
fn discarding_the_first_wait_after_expiry_stops_the_probe() {
    let pool = drained(Instant::now() - MAX_IDLE - Duration::from_secs(1), |_| {});
    let a = pool.try_enter().unwrap();
    let _b = pool.try_enter().unwrap();
    let mut work = std::pin::pin!(new_wait(&a));
    let mut cx = Context::from_waker(Waker::noop());
    assert_eq!(work.as_mut().poll(&mut cx), Poll::Pending);
    assert_eq!(pool.ramping.load(Relaxed), Stage::Cold as u8);
    a.inline.clock_micros.store(u32::MAX, Relaxed);
    a.inline.clock_waits.store(0, Relaxed);
    assert_eq!(work.as_mut().poll(&mut cx), Poll::Pending);
    assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
    assert_eq!(pool.load().concurrency_limit, 2);
}

#[test]
fn an_expiry_decision_cannot_outlive_a_completion_or_cancellation() {
    let now = Instant::now();
    for complete in [false, true] {
        let pool = drained(now - MAX_IDLE - Duration::from_secs(1), |_| {});
        let _a = pool.try_enter().unwrap();
        let b = pool.try_enter().unwrap();
        assert!(pool.stage(Stage::Clock, Duration::ZERO, now, Some(KEY)));
        // The lock is released between discarding history and recording
        // the new wait. The second permit can resolve in that interval.
        if complete {
            pool.observe(Some(KEY), 1_000, 100, now, PollProfile::Ready);
        } else {
            drop(b);
        }
        pool.try_cold(
            Some(KEY),
            Duration::from_millis(200),
            Duration::ZERO,
            now,
            || unreachable!(),
        );
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
        let recorded = pool
            .state
            .lock()
            .unwrap()
            .feedback
            .as_ref()
            .unwrap()
            .cold
            .is_some();
        assert!(!recorded);
        assert_eq!(pool.load().concurrency_limit, 2);
    }
}
