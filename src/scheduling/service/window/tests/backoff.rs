use super::*;

#[test]
fn an_automatic_refusal_constrains_the_next_burst_until_confirmation_or_drain() {
    for window in [WindowPolicy::Automatic, WindowPolicy::Bounded] {
        let pool = ServicePool::new(ServiceSchedule {
            max_in_flight: 1,
            per_replica: 64,
            window,
            ..ServiceSchedule::default()
        });
        let start = Instant::now() + Duration::from_secs(60);
        let mut live = Vec::new();
        for _ in 1..=8 {
            live.push(pool.try_enter().unwrap());
            pool.try_cold(
                Some(KEY),
                Duration::from_millis(5),
                Duration::from_micros(1),
                start,
                || u64::MAX,
            );
        }
        live.push(pool.try_enter().unwrap());
        pool.observe(Some(KEY), 1000, 500, start, PollProfile::Ready);
        assert_eq!(pool.load().concurrency_limit, 4);
        drop(live);
        assert_eq!(pool.load().concurrency_limit, 1);
        let mut state = pool.state.lock().unwrap();
        let control = state.feedback.as_mut().unwrap();
        assert_eq!(pool.ramping.load(Relaxed), Stage::Stopped as u8);
        if window == WindowPolicy::Bounded {
            assert_eq!(control.refused_at, None);
            continue;
        }
        assert_eq!(control.retry_target(2, 64), 8);
        assert_eq!(control.retry_target(8, 16), 9);
        assert!(!control.faster_veto);
        assert_eq!(round(control, 8, 10_000_000, 5000), Some(4000));
        assert!(control.suspicious_reply(1000));
        pool.reset_feedback(control);
        assert!(control.refused_at.is_none());
        assert_eq!(control.retry_target(2, 64), 64);
    }
}

#[test]
fn extra_clock_credits_obey_the_same_retry_limit_as_ordinary_growth() {
    use super::super::super::ChannelScope;
    use std::task::{Context, Waker};

    let pool = ServicePool::new(ServiceSchedule {
        max_in_flight: 1,
        per_replica: 64,
        window: WindowPolicy::Automatic,
        backpressure: true,
        ..ServiceSchedule::default()
    });
    {
        let mut state = pool.state.lock().unwrap();
        let control = state.feedback.as_mut().unwrap();
        control.refused_at = Some(4);
        control.faster_veto = true;
        pool.reset_feedback(control);
    }
    let permit = pool.try_enter().unwrap();
    let scope = ChannelScope {
        name: "caller",
        grant: None,
    };
    let wait = Default::default();
    let mut waiting =
        Box::pin(pool.enter(scope, "caller", Default::default(), None, &wait, || Ok(())));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(waiting.as_mut().poll(&mut cx).is_pending());
    pool.observe(
        Some(KEY),
        5_000_000,
        1000,
        Instant::now(),
        PollProfile::Clock,
    );
    let (width, target) = {
        let state = pool.state.lock().unwrap();
        let control = state.feedback.as_ref().unwrap();
        (state.window, control.ramp.as_ref().map(|r| r.target))
    };
    drop((permit, waiting));
    assert!(width <= 2);
    // A host without memory headroom may refuse the extra credits.
    if let Some(target) = target {
        assert_eq!(target, 3);
    }
    assert_eq!(pool.load().running, 0);
    assert_eq!(pool.load().concurrency_limit, 1);
}
