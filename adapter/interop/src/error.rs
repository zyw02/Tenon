use std::{fmt, io};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct ErrorMetadata {
    name: Option<String>,
    domain_code: Option<String>,
}

/// An interop failure with a stable protocol code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InteropError {
    code: String,
    message: String,
    stage: String,
    started: bool,
    metadata: Option<Box<ErrorMetadata>>,
}

impl InteropError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            stage: "host".into(),
            started: false,
            metadata: None,
        }
    }

    pub(crate) fn with_started(mut self, started: bool) -> Self {
        self.started = started;
        self
    }

    pub(crate) fn with_stage(mut self, stage: impl Into<String>) -> Self {
        self.stage = stage.into();
        self
    }

    pub fn code(&self) -> &str {
        &self.code
    }

    pub fn message(&self) -> &str {
        &self.message
    }

    pub fn stage(&self) -> &str {
        &self.stage
    }

    pub fn name(&self) -> Option<&str> {
        self.metadata.as_ref()?.name.as_deref()
    }

    pub fn domain_code(&self) -> Option<&str> {
        self.metadata.as_ref()?.domain_code.as_deref()
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.metadata.get_or_insert_with(Default::default).name = Some(name.into());
        self
    }

    pub fn with_domain_code(mut self, domain_code: impl Into<String>) -> Self {
        self.metadata
            .get_or_insert_with(Default::default)
            .domain_code = Some(domain_code.into());
        self
    }

    /// Whether the request may have started executing at its provider.
    pub fn started(&self) -> bool {
        self.started
    }

    pub(crate) fn invalid(message: impl Into<String>) -> Self {
        Self::new("invalid_request", message)
    }

    pub(crate) fn permission(message: impl Into<String>) -> Self {
        Self::new("permission_denied", message)
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self::new("dependency_unavailable", message)
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self::new("internal", message)
    }
}

impl fmt::Display for InteropError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for InteropError {}

impl From<io::Error> for InteropError {
    fn from(error: io::Error) -> Self {
        Self::internal(error.to_string())
    }
}

pub type Result<T> = std::result::Result<T, InteropError>;
