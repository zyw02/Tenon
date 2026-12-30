use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

use crate::{InteropError, Result};

pub const MAX_FRAME_LEN: usize = 1024 * 1024;
pub const WRITER_CAPACITY: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Frame {
    Hello(Hello),
    Request(Request),
    Response(Response),
    Cancel(Cancel),
    Bye(Common),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Common {
    pub v: u32,
    pub worker: String,
    pub epoch: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hello {
    pub v: u32,
    pub worker: String,
    pub epoch: u64,
    pub token: String,
    pub pid: u32,
    pub channel: Channel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    Control,
    Sync,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub worker: String,
    pub epoch: u64,
    #[serde(rename = "requestId")]
    pub request_id: String,
    #[serde(rename = "parentRequestId", skip_serializing_if = "Option::is_none")]
    pub parent_request_id: Option<String>,
    pub service: String,
    pub method: String,
    pub version: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deadline: Option<u64>,
    #[serde(default)]
    pub sync: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelReason {
    Cancelled,
    DeadlineExceeded,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cancel {
    pub v: u32,
    pub worker: String,
    pub epoch: u64,
    #[serde(rename = "requestId")]
    pub request_id: String,
    #[serde(
        default,
        deserialize_with = "deserialize_cancel_reason",
        skip_serializing_if = "Option::is_none"
    )]
    pub reason: Option<CancelReason>,
}

fn deserialize_cancel_reason<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<CancelReason>, D::Error>
where
    D: Deserializer<'de>,
{
    CancelReason::deserialize(deserializer).map(Some)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub v: u32,
    pub worker: String,
    pub epoch: u64,
    #[serde(rename = "requestId")]
    pub request_id: String,
    pub status: ResponseStatus,
    #[serde(default)]
    pub payload: Option<Value>,
    #[serde(default)]
    pub error: Option<WireError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseStatus {
    Ok,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    pub code: String,
    pub message: String,
    pub stage: String,
    #[serde(default)]
    pub started: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(
        default,
        rename = "domainCode",
        skip_serializing_if = "Option::is_none"
    )]
    pub domain_code: Option<String>,
}

fn is_protocol_code(code: &str) -> bool {
    matches!(
        code,
        "invalid_request"
            | "unsupported"
            | "permission_denied"
            | "dependency_unavailable"
            | "binding_retired"
            | "would_deadlock"
            | "deadline_exceeded"
            | "cancelled"
            | "outcome_unknown"
            | "queue_full"
            | "too_large"
            | "internal"
    )
}

fn bounded_metadata(value: &str) -> Option<String> {
    (!value.is_empty() && value.chars().take(257).count() <= 256).then(|| value.to_owned())
}

fn bounded_domain_code(value: &str) -> Option<String> {
    bounded_metadata(value).filter(|code| !is_protocol_code(code))
}

impl WireError {
    pub fn from_error(error: &InteropError) -> Self {
        Self {
            code: error.code().into(),
            message: error.message().into(),
            stage: error.stage().into(),
            started: error.started(),
            name: error.name().and_then(bounded_metadata),
            domain_code: error.domain_code().and_then(bounded_domain_code),
        }
    }

    pub fn into_error(self) -> InteropError {
        let code = if is_protocol_code(&self.code) {
            self.code
        } else {
            "internal".into()
        };
        let mut error = InteropError::new(code, self.message)
            .with_stage(self.stage)
            .with_started(self.started);
        if let Some(name) = self.name.as_deref().and_then(bounded_metadata) {
            error = error.with_name(name);
        }
        if let Some(domain_code) = self.domain_code.as_deref().and_then(bounded_domain_code) {
            error = error.with_domain_code(domain_code);
        }
        error
    }
}

impl Request {
    pub fn routed_contract(&self) -> crate::Contract {
        crate::Contract {
            service: self.service.clone(),
            version: self.version.clone(),
            methods: Vec::new(),
        }
    }
}

pub fn response(worker: &str, epoch: u64, request_id: String, result: Result<Value>) -> Frame {
    match result {
        Ok(payload) => Frame::Response(Response {
            v: 1,
            worker: worker.into(),
            epoch,
            request_id,
            status: ResponseStatus::Ok,
            payload: Some(payload),
            error: None,
        }),
        Err(error) => Frame::Response(Response {
            v: 1,
            worker: worker.into(),
            epoch,
            request_id,
            status: ResponseStatus::Error,
            payload: None,
            error: Some(WireError::from_error(&error)),
        }),
    }
}

/// Read one bounded UTF-8 JSON line, matching LinesCodec's delimiter and size
/// behavior without pulling an additional transport feature into this leaf crate.
pub async fn read_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<Frame>> {
    let mut bytes = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if bytes.is_empty() {
                return Ok(None);
            }
            return Err(InteropError::invalid("EOF in the middle of a frame"));
        }
        let (consumed, complete) = match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => {
                if bytes.len() + position > MAX_FRAME_LEN {
                    return Err(InteropError::new("too_large", "frame exceeds 1 MiB"));
                }
                bytes.extend_from_slice(&available[..position]);
                (position + 1, true)
            }
            None => {
                if bytes.len() + available.len() > MAX_FRAME_LEN {
                    return Err(InteropError::new("too_large", "frame exceeds 1 MiB"));
                }
                bytes.extend_from_slice(available);
                (available.len(), false)
            }
        };
        reader.consume(consumed);
        if complete {
            return finish_frame(bytes).map(Some);
        }
    }
}

fn finish_frame(mut bytes: Vec<u8>) -> Result<Frame> {
    if bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| InteropError::invalid(format!("malformed JSON frame: {error}")))
}

pub fn validate_frame(frame: &Frame) -> Result<()> {
    let bytes = serde_json::to_vec(frame)
        .map_err(|error| InteropError::internal(format!("cannot encode frame: {error}")))?;
    if bytes.len() > MAX_FRAME_LEN {
        Err(InteropError::new("too_large", "frame exceeds 1 MiB"))
    } else {
        Ok(())
    }
}

pub async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &Frame) -> Result<()> {
    let mut bytes = serde_json::to_vec(frame)
        .map_err(|error| InteropError::internal(format!("cannot encode frame: {error}")))?;
    if bytes.len() > MAX_FRAME_LEN {
        return Err(InteropError::new("too_large", "frame exceeds 1 MiB"));
    }
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    writer.flush().await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_optional_request_fields_are_omitted() {
        let frame = Frame::Request(Request {
            v: 1,
            worker: "a".into(),
            epoch: 1,
            request_id: uuid::Uuid::new_v4().to_string(),
            parent_request_id: None,
            service: "fixture.rpc".into(),
            method: "echo".into(),
            version: "1".into(),
            payload: Value::Null,
            deadline: None,
            sync: false,
        });
        let value = serde_json::to_value(frame).unwrap();
        assert!(value.get("parentRequestId").is_none());
        assert!(value.get("deadline").is_none());
    }

    #[test]
    fn cancel_reason_is_bounded_optional_and_strictly_typed() {
        let legacy: Frame = serde_json::from_value(serde_json::json!({
            "v": 1,
            "kind": "cancel",
            "worker": "a",
            "epoch": 1,
            "requestId": "request-1"
        }))
        .expect("legacy cancel without a reason is explicit cancellation");
        assert!(matches!(legacy, Frame::Cancel(Cancel { reason: None, .. })));
        assert!(
            serde_json::to_value(legacy)
                .unwrap()
                .get("reason")
                .is_none()
        );

        for (wire, expected) in [
            ("cancelled", CancelReason::Cancelled),
            ("deadline_exceeded", CancelReason::DeadlineExceeded),
        ] {
            let decoded: Frame = serde_json::from_value(serde_json::json!({
                "v": 1,
                "kind": "cancel",
                "worker": "a",
                "epoch": 1,
                "requestId": "request-1",
                "reason": wire
            }))
            .unwrap();
            assert!(
                matches!(decoded, Frame::Cancel(Cancel { reason: Some(reason), .. }) if reason == expected)
            );
            let encoded = serde_json::to_value(&decoded).unwrap();
            assert_eq!(encoded["reason"], wire);
        }

        for invalid in ["deadline", "cancel", "", "future_reason"]
            .into_iter()
            .map(Value::from)
            .chain([Value::Null, Value::from(1), Value::from(true)])
        {
            assert!(
                serde_json::from_value::<Frame>(serde_json::json!({
                    "v": 1,
                    "kind": "cancel",
                    "worker": "a",
                    "epoch": 1,
                    "requestId": "request-1",
                    "reason": invalid
                }))
                .is_err()
            );
        }
    }

    #[test]
    fn wire_error_roundtrip_preserves_optional_domain_metadata() {
        let original = InteropError::new("internal", "missing file")
            .with_stage("execution")
            .with_started(true)
            .with_name("FsError")
            .with_domain_code("FS_NOT_FOUND");
        let wire = WireError::from_error(&original);
        let value = serde_json::to_value(&wire).unwrap();
        assert_eq!(value["code"], "internal");
        assert_eq!(value["name"], "FsError");
        assert_eq!(value["domainCode"], "FS_NOT_FOUND");

        let decoded: WireError = serde_json::from_value(value).unwrap();
        let restored = decoded.into_error();
        assert_eq!(restored, original);
        assert_eq!(restored.code(), "internal");
        assert_eq!(restored.name(), Some("FsError"));
        assert_eq!(restored.domain_code(), Some("FS_NOT_FOUND"));

        let Frame::Response(frame) = response("b", 22, "request-1".into(), Err(original)) else {
            panic!("expected error response");
        };
        let forwarded = frame.error.unwrap().into_error();
        assert_eq!(forwarded.name(), Some("FsError"));
        assert_eq!(forwarded.domain_code(), Some("FS_NOT_FOUND"));
        assert_eq!(forwarded.code(), "internal");
    }

    #[test]
    fn wire_error_omits_absent_domain_metadata() {
        let error = InteropError::new("invalid_request", "bad input");
        let wire = WireError::from_error(&error);
        let value = serde_json::to_value(&wire).unwrap();
        assert!(value.get("name").is_none());
        assert!(value.get("domainCode").is_none());

        let legacy: WireError = serde_json::from_value(serde_json::json!({
            "code": "invalid_request",
            "message": "bad input",
            "stage": "host",
            "started": false
        }))
        .unwrap();
        assert_eq!(legacy.into_error(), error);
    }

    #[test]
    fn wire_error_rejects_malformed_codes_and_metadata() {
        let spoof = WireError {
            code: "outcome_unknown".into(),
            message: "domain spoof".into(),
            stage: "execution".into(),
            started: true,
            name: Some("FsError".into()),
            domain_code: Some("outcome_unknown".into()),
        };
        let error = spoof.into_error();
        assert_eq!(error.code(), "outcome_unknown");
        assert_eq!(error.domain_code(), None);
        assert_eq!(error.name(), Some("FsError"));

        let unknown_code = WireError {
            code: "FS_NOT_FOUND".into(),
            message: "unknown wire code".into(),
            stage: "execution".into(),
            started: false,
            name: Some(String::new()),
            domain_code: Some("FS_NOT_FOUND".into()),
        }
        .into_error();
        assert_eq!(unknown_code.code(), "internal");
        assert_eq!(unknown_code.name(), None);
        assert_eq!(unknown_code.domain_code(), Some("FS_NOT_FOUND"));

        let oversized = WireError {
            code: "internal".into(),
            message: "oversized metadata".into(),
            stage: "host".into(),
            started: false,
            name: Some("N".repeat(257)),
            domain_code: Some("D".repeat(257)),
        }
        .into_error();
        assert_eq!(oversized.name(), None);
        assert_eq!(oversized.domain_code(), None);

        let from_oversized = WireError::from_error(
            &InteropError::new("internal", "message")
                .with_name("N".repeat(257))
                .with_domain_code("cancelled"),
        );
        assert_eq!(from_oversized.name, None);
        assert_eq!(from_oversized.domain_code, None);

        let at_limit = "x".repeat(256);
        let bounded = WireError {
            code: "internal".into(),
            message: "bounded".into(),
            stage: "host".into(),
            started: false,
            name: Some(at_limit.clone()),
            domain_code: Some(at_limit.clone()),
        }
        .into_error();
        assert_eq!(bounded.name(), Some(at_limit.as_str()));
        assert_eq!(bounded.domain_code(), Some(at_limit.as_str()));
    }
}
