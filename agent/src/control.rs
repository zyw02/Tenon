use std::collections::BTreeMap;

use aios_kernel::{DependencyMember, ServiceKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Result, slot};

slot!(Control, "agent.control", dyn ControlProvider);

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ControlAddress {
    Command { name: String },
    SessionAction { plugin: String, action: String },
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlSpec {
    pub address: ControlAddress,
    pub description: Option<String>,
    pub required_scopes: Vec<String>,
    pub requires_auth: bool,
    pub accepts_args: bool,
    pub schema: Option<Value>,
    #[serde(default, skip_serializing_if = "ControlInvocation::is_provider")]
    pub invocation: ControlInvocation,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlInvocation {
    #[default]
    Provider,
    ContextCompaction,
}

impl ControlInvocation {
    fn is_provider(&self) -> bool {
        *self == Self::Provider
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRequest {
    pub address: ControlAddress,
    pub args: Option<String>,
    #[serde(
        default,
        deserialize_with = "present_payload",
        skip_serializing_if = "Option::is_none"
    )]
    pub payload: Option<Value>,
}

fn present_payload<'de, D: serde::Deserializer<'de>>(
    reader: D,
) -> std::result::Result<Option<Value>, D::Error> {
    Value::deserialize(reader).map(Some)
}

/// The ingress supplies this grant after authenticating the caller and resolving the Agent.
#[derive(Serialize)]
pub struct ControlCaller<'a> {
    pub sender: Option<&'a str>,
    pub channel: &'a str,
    pub authorized: bool,
    pub shared_gateway: bool,
    pub scopes: &'a [&'a str],
}

#[derive(Serialize)]
pub struct ControlTarget<'a> {
    pub agent: &'a str,
    pub session: Option<&'a str>,
    pub epoch: Option<u64>,
}

/// An event produced by a session-bound command in its native runtime.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ControlEvent {
    #[serde(rename = "type")]
    pub kind: String,
    /// Sequence in the native invocation's session view.
    pub seq: u64,
    pub time: u64,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignorable: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlOutcome {
    pub result: Value,
    pub events: Vec<ControlEvent>,
}

pub trait ControlProvider: Send + Sync {
    fn list(&self) -> Result<Vec<ControlSpec>>;

    fn invoke(
        &self,
        target: &ControlTarget<'_>,
        caller: &ControlCaller<'_>,
        request: &ControlRequest,
    ) -> Result<Value>;

    /// Return session events to commit before the caller receives the result.
    fn invoke_recorded(
        &self,
        target: &ControlTarget<'_>,
        caller: &ControlCaller<'_>,
        request: &ControlRequest,
    ) -> Result<ControlOutcome> {
        Ok(ControlOutcome {
            result: self.invoke(target, caller, request)?,
            events: Vec::new(),
        })
    }
}

impl ControlSpec {
    fn allows_scope(&self, caller: &ControlCaller<'_>, scope: &str) -> bool {
        let has = |scope| caller.scopes.contains(&scope);
        if has(scope) {
            return true;
        }
        if !scope.starts_with("operator.") {
            return false;
        }
        if has("operator.admin") {
            return true;
        }
        if !matches!(self.address, ControlAddress::SessionAction { .. }) {
            return false;
        }
        // OpenClaw's session-action dispatcher inherits related operator scopes.
        (has("operator.write")
            && matches!(
                scope,
                "operator.read"
                    | "operator.talk"
                    | "operator.cron"
                    | "operator.sessions.read"
                    | "operator.sessions.write"
            ))
            || (scope == "operator.sessions.read"
                && (has("operator.read") || has("operator.sessions.write")))
    }

    pub(crate) fn admit(&self, caller: &ControlCaller<'_>, request: &ControlRequest) -> Result<()> {
        if (self.requires_auth || !self.required_scopes.is_empty()) && !caller.authorized {
            return Err("control operation requires an authorized sender".into());
        }
        if let Some(scope) = self
            .required_scopes
            .iter()
            .find(|scope| !self.allows_scope(caller, scope))
        {
            return Err(format!("control operation requires scope {scope}").into());
        }
        match &self.address {
            ControlAddress::Command { .. } => {
                if request.payload.is_some()
                    || (!self.accepts_args
                        && request
                            .args
                            .as_ref()
                            .is_some_and(|args| !args.trim().is_empty()))
                {
                    return Err("invalid arguments for this command".into());
                }
            }
            ControlAddress::SessionAction { .. } if request.args.is_some() => {
                return Err("a session action takes a JSON payload".into());
            }
            ControlAddress::SessionAction { .. } => {}
        }
        Ok(())
    }
}

pub(crate) struct BoundControl {
    pub spec: ControlSpec,
    pub key: ServiceKey,
    pub component: &'static str,
}

pub(crate) fn collect_controls<'a>(
    providers: impl Iterator<Item = DependencyMember<'a, Control>>,
) -> Result<BTreeMap<ControlAddress, BoundControl>> {
    let mut controls = BTreeMap::new();
    for binding in providers {
        let (specs, component) =
            binding.call(|provider, ctx| (provider.list(), ctx.component()))?;
        for spec in specs? {
            let valid = |name: &str| !name.trim().is_empty() && name.len() <= 128;
            let valid_address = match &spec.address {
                ControlAddress::Command { name } => valid(name),
                ControlAddress::SessionAction { plugin, action } => valid(plugin) && valid(action),
            };
            if !valid_address
                || spec.required_scopes.iter().any(|scope| !valid(scope))
                || (spec.invocation == ControlInvocation::ContextCompaction
                    && !matches!(spec.address, ControlAddress::Command { .. }))
            {
                return Err("invalid control descriptor".into());
            }
            let address = spec.address.clone();
            if controls
                .insert(
                    address.clone(),
                    BoundControl {
                        spec,
                        key: binding.key(),
                        component,
                    },
                )
                .is_some()
            {
                return Err(format!("duplicate control operation {address:?}").into());
            }
        }
    }
    Ok(controls)
}
