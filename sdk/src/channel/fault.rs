//! Application-owned failures. The frame keeps the v0.1 failure schema.
//! Only an explicit ApplicationError may put business data on the wire.
use super::*;
use serde::{Deserialize, Serialize};

const LIMIT: usize = 8192;
const CODE: &str = "application_error";

/// Deliberately public information. Never wrap a raw exception or debug dump.
/// Use short, stable ASCII identifiers for name and code. Payloads exceeding
/// 8 KiB (including the JSON envelope) are reduced to a generic service error.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationError {
    pub name: String,
    pub code: String,
    pub message: String,
    pub data: Value,
}

impl std::fmt::Display for ApplicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({}): {}", self.name, self.code, self.message)
    }
}
impl std::error::Error for ApplicationError {}

impl ApplicationError {
    fn valid(&self) -> bool {
        let id = |s: &str| {
            (1..=128).contains(&s.len())
                && s.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b'-'))
        };
        id(&self.name) && id(&self.code) && !self.message.trim().is_empty()
    }

    pub(super) fn failure(&self) -> Option<Failure> {
        if !self.valid() {
            return None;
        }
        let message = serde_json::to_string(self).ok()?;
        (message.len() <= LIMIT).then(|| Failure {
            code: CODE.into(),
            message,
            stage: Stage::Execution,
            started: Some(true),
        })
    }
}

impl RemoteError {
    /// Decode a public application rejection. Admission, deadline and unknown
    /// outcomes never become business failures and must retain their semantics.
    pub fn application(&self) -> Option<ApplicationError> {
        let failure = &self.0;
        if failure.code != CODE
            || failure.message.len() > LIMIT
            || failure.stage != Stage::Execution
            || failure.started != Some(true)
        {
            return None;
        }
        serde_json::from_str::<ApplicationError>(&failure.message)
            .ok()
            .filter(ApplicationError::valid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_bounded_execution_failures_are_business_errors() {
        let mut error = ApplicationError {
            name: "OrderError".into(),
            code: "NO_STOCK".into(),
            message: "缺货".into(),
            data: serde_json::json!([0, false, null]),
        };
        let mut receipt = RemoteError(error.failure().unwrap());
        assert_eq!(receipt.application(), Some(error.clone()));
        assert!(!receipt.confirmed_not_started());
        receipt.0.stage = Stage::Admission;
        assert_eq!(receipt.application(), None);
        receipt.0.stage = Stage::Execution;
        receipt.0.started = None;
        assert_eq!(receipt.application(), None);
        error.code.clear();
        assert!(error.failure().is_none());
        error.code = "NO_STOCK".into();
        error.message = "x".repeat(LIMIT);
        assert!(error.failure().is_none());
    }
}
