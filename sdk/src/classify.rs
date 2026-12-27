//! Shared by the resident SDK and the loader. The destination types are
//! those of the receiving SDK. Only owned data crosses the image boundary.
use super::{AffinityError, Failure, FailureKind, RouteError};
use plugin_sdk::{
    CallError, ComponentError, ScheduleError,
    affinity::AffinityError as Affinity,
    channel::{OutcomeUnknown, RemoteError},
    routing::RouteError as Route,
};

fn scheduling(mut error: &CallError) -> Option<&ScheduleError> {
    while let CallError::NamedService { error: inner, .. } = error {
        error = inner;
    }
    match error {
        CallError::Scheduling(reason) => Some(reason),
        _ => None,
    }
}

pub(super) fn classify(error: ComponentError) -> Failure {
    let kind = if error.is::<OutcomeUnknown>() {
        FailureKind::OutcomeUnknown
    } else if let Some(reason) = error.downcast_ref::<Route>() {
        FailureKind::Route(match reason {
            Route::Denied => RouteError::Denied,
            Route::Unsupported => RouteError::Unsupported,
            Route::Unavailable => RouteError::Unavailable,
            Route::Draining => RouteError::Draining,
        })
    } else if let Some(reason) = error.downcast_ref::<Affinity>() {
        FailureKind::Affinity(match reason {
            Affinity::Denied => AffinityError::Denied,
            Affinity::Unsupported => AffinityError::Unsupported,
            Affinity::Unavailable => AffinityError::Unavailable,
            Affinity::Stale => AffinityError::Stale,
            Affinity::Closed => AffinityError::Closed,
            Affinity::InTransition => AffinityError::InTransition,
            Affinity::Exhausted => AffinityError::Exhausted,
            Affinity::Retired => AffinityError::Retired,
        })
    } else if let Some(reason) = error.downcast_ref::<RemoteError>() {
        if reason.confirmed_not_started() {
            FailureKind::NotStarted
        } else {
            FailureKind::OutcomeUnknown
        }
    } else {
        match error
            .downcast_ref::<ScheduleError>()
            .or_else(|| error.downcast_ref::<CallError>().and_then(scheduling))
        {
            Some(ScheduleError::Busy) => FailureKind::Busy,
            Some(ScheduleError::QueueFull) => FailureKind::QueueFull,
            Some(ScheduleError::DeadlineExceeded) => FailureKind::DeadlineExceeded,
            Some(ScheduleError::Cancelled) => FailureKind::Cancelled,
            _ => FailureKind::Other,
        }
    };
    Failure {
        kind,
        message: error.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_sdk::envelope::{Failure as Receipt, Stage};

    #[test]
    fn only_a_consistent_negative_receipt_certifies_no_execution() {
        for (stage, started, expected) in [
            (Stage::Admission, Some(false), FailureKind::NotStarted),
            (Stage::Queue, Some(false), FailureKind::NotStarted),
            (Stage::Execution, Some(false), FailureKind::OutcomeUnknown),
            (Stage::Cleanup, Some(false), FailureKind::OutcomeUnknown),
            (Stage::Queue, None, FailureKind::OutcomeUnknown),
            (Stage::Execution, Some(true), FailureKind::OutcomeUnknown),
        ] {
            let failure = classify(
                RemoteError(Receipt {
                    code: "deadline_exceeded".into(),
                    message: "deadline_exceeded".into(),
                    stage,
                    started,
                })
                .into(),
            );
            assert_eq!(failure.kind, expected);
        }
    }
}
