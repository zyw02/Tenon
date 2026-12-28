use std::{collections::HashMap, future::Future, path::PathBuf, pin::Pin, time::Duration};

use serde_json::Value;

use crate::Result;

pub type BoxFuture = Pin<Box<dyn Future<Output = Result<Value>> + Send + 'static>>;

/// A synchronous or asynchronous method exported under a dedicated service slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Method {
    pub name: String,
    pub sync: bool,
}

impl Method {
    pub fn new(name: impl Into<String>, sync: bool) -> Self {
        Self {
            name: name.into(),
            sync,
        }
    }
}

/// An explicit, versioned consumer/provider contract.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contract {
    pub service: String,
    pub version: String,
    pub methods: Vec<Method>,
}

impl Contract {
    pub fn new(
        service: impl Into<String>,
        version: impl Into<String>,
        methods: Vec<Method>,
    ) -> Self {
        Self {
            service: service.into(),
            version: version.into(),
            methods,
        }
    }

    pub fn method(&self, name: &str) -> Option<&Method> {
        self.methods.iter().find(|method| method.name == name)
    }
}

/// Options for a call originating in Rust.
#[derive(Debug, Clone)]
pub struct CallOptions {
    pub timeout: Option<Duration>,
    pub parent_request_id: Option<String>,
}

impl Default for CallOptions {
    fn default() -> Self {
        Self {
            timeout: Some(Duration::from_secs(30)),
            parent_request_id: None,
        }
    }
}

/// A fully identified call passed to a Rust contract provider.
#[derive(Debug, Clone)]
pub struct RoutedCall {
    pub consumer: String,
    pub provider: String,
    pub contract: Contract,
    pub method: String,
    pub payload: Value,
    /// Parent request UUID, when this is a nested call.
    pub parent: Option<String>,
    /// Absolute Unix time in milliseconds.
    pub deadline: Option<u64>,
}

/// A Rust implementation of one dedicated provider contract.
pub trait ContractInvoker: Send + Sync + 'static {
    fn call(&self, call: RoutedCall) -> BoxFuture;
}

/// Configuration for one isolated worker process.
#[derive(Debug, Clone)]
pub struct WorkerSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: HashMap<String, String>,
    pub startup_timeout: Duration,
    /// Pipe stdin and stdout. Neither stream carries protocol frames.
    pub pipe_stdio: bool,
}

impl WorkerSpec {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            ..Self::default()
        }
    }
}

impl Default for WorkerSpec {
    fn default() -> Self {
        Self {
            program: PathBuf::new(),
            args: Vec::new(),
            cwd: None,
            env: HashMap::new(),
            startup_timeout: Duration::from_secs(10),
            pipe_stdio: false,
        }
    }
}
