//! Dedicated routing from worker calls into the committed kernel registry.

use std::sync::Arc;

use kernel::Kernel;
use plugin_sdk::ComponentError;
use serde_json::{Value, json};
use unified_adapter_interop::{BoxFuture, ContractInvoker, InteropError, RoutedCall};

use crate::contracts::{
    ContractDescriptor, DshFsService, DshSystemPromptService, DshTerminalsService,
    DshToolRootService, DshToolsService, DshWorkingDirectoryService,
};

/// One service-specific invoker. There is no operation that accepts an
/// arbitrary service or method outside the mounted descriptor.
pub struct KernelInvoker {
    kernel: Arc<Kernel>,
    scope: String,
    descriptor: &'static ContractDescriptor,
}

impl KernelInvoker {
    pub fn new(
        kernel: Arc<Kernel>,
        scope: impl Into<String>,
        descriptor: &'static ContractDescriptor,
    ) -> Self {
        Self {
            kernel,
            scope: scope.into(),
            descriptor,
        }
    }
}

fn failure(code: &str, message: impl Into<String>) -> InteropError {
    InteropError::new(code, message)
}

fn component(error: ComponentError) -> InteropError {
    match error.downcast::<InteropError>() {
        Ok(error) => *error,
        Err(error) => failure("internal", error.to_string()),
    }
}

fn arguments(call: &RoutedCall) -> unified_adapter_interop::Result<Vec<Value>> {
    call.payload
        .get("args")
        .and_then(Value::as_array)
        .cloned()
        .ok_or_else(|| failure("invalid_request", "DSH service call requires an args array"))
}

fn required(arguments: &[Value], index: usize) -> unified_adapter_interop::Result<Value> {
    arguments.get(index).cloned().ok_or_else(|| {
        failure(
            "invalid_request",
            format!("missing service argument {index}"),
        )
    })
}

fn optional(arguments: &[Value], index: usize) -> Option<Value> {
    arguments
        .get(index)
        .cloned()
        .filter(|value| !value.is_null())
}

impl ContractInvoker for KernelInvoker {
    fn call(&self, call: RoutedCall) -> BoxFuture {
        let result = (|| {
            if call.contract.service != self.descriptor.service
                || call.contract.version != self.descriptor.version.to_string()
                || !self
                    .descriptor
                    .methods
                    .iter()
                    .any(|method| method.name == call.method)
            {
                return Err(failure(
                    "unsupported",
                    "method is outside the mounted DSH descriptor",
                ));
            }
            let arguments = arguments(&call)?;
            Ok((
                self.kernel.clone(),
                self.scope.clone(),
                self.descriptor,
                call.method,
                arguments,
            ))
        })();
        Box::pin(async move {
            let (kernel, scope, descriptor, method, arguments) = result?;
            match (descriptor.service, method.as_str()) {
                ("dsh.fs", "resolve") => {
                    let path = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let options = optional(&arguments, 1).unwrap_or_else(|| json!({}));
                    let service = kernel.service::<DshFsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs is not assembled")
                    })?;
                    DshFsService::bind(&service)
                        .resolve(path, options)
                        .await
                        .map_err(component)
                }
                ("dsh.fs", "stat") => {
                    let target = required(&arguments, 0)?;
                    let signal = optional(&arguments, 1);
                    let service = kernel.service::<DshFsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs is not assembled")
                    })?;
                    DshFsService::bind(&service)
                        .stat(target, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.fs", "readText") => {
                    let target = required(&arguments, 0)?;
                    let signal = optional(&arguments, 1);
                    let service = kernel.service::<DshFsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs is not assembled")
                    })?;
                    let text = DshFsService::bind(&service)
                        .read_text(target, signal)
                        .await
                        .map_err(component)?;
                    Ok(Value::String(text))
                }
                ("dsh.fs", "processPath") => {
                    let target = required(&arguments, 0)?;
                    let service = kernel.service::<DshFsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs is not assembled")
                    })?;
                    let path = DshFsService::bind(&service)
                        .process_path(target)
                        .await
                        .map_err(component)?;
                    Ok(Value::String(path))
                }
                ("dsh.tools", "register") => {
                    let tool = required(&arguments, 0)?;
                    let service = kernel.service::<DshToolsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.tools is not assembled")
                    })?;
                    DshToolsService::bind(&service)
                        .register(tool)
                        .await
                        .map_err(component)
                }
                ("dsh.tools.root", "setRoot") => {
                    let registry = required(&arguments, 0)?;
                    let service =
                        kernel
                            .service::<DshToolRootService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.tools.root is not assembled")
                            })?;
                    DshToolRootService::bind(&service)
                        .set_root(registry)
                        .await
                        .map_err(component)
                }
                ("dsh.systemPrompt", "section") => {
                    let section = required(&arguments, 0)?;
                    let service = kernel
                        .service::<DshSystemPromptService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.systemPrompt is not assembled",
                            )
                        })?;
                    DshSystemPromptService::bind(&service)
                        .section(section)
                        .await
                        .map_err(component)
                }
                ("dsh.systemPrompt", "getSectionOrder") => {
                    let name = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let service = kernel
                        .service::<DshSystemPromptService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.systemPrompt is not assembled",
                            )
                        })?;
                    let order = DshSystemPromptService::bind(&service)
                        .get_section_order(name)
                        .await
                        .map_err(component)?;
                    Ok(json!(order))
                }
                ("dsh.terminals", "spawn") => {
                    let owner = required(&arguments, 0)?;
                    let request = required(&arguments, 1)?;
                    let signal = optional(&arguments, 2);
                    let service =
                        kernel
                            .service::<DshTerminalsService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.terminals is not assembled")
                            })?;
                    DshTerminalsService::bind(&service)
                        .spawn(owner, request, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.terminals", "startSend") => {
                    let owner = required(&arguments, 0)?;
                    let id = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let request = required(&arguments, 2)?;
                    let service =
                        kernel
                            .service::<DshTerminalsService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.terminals is not assembled")
                            })?;
                    DshTerminalsService::bind(&service)
                        .start_send(owner, id, request)
                        .await
                        .map_err(component)
                }
                ("dsh.terminals", "read") => {
                    let owner = required(&arguments, 0)?;
                    let id = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let request = optional(&arguments, 2).unwrap_or_else(|| json!({}));
                    let service =
                        kernel
                            .service::<DshTerminalsService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.terminals is not assembled")
                            })?;
                    DshTerminalsService::bind(&service)
                        .read(owner, id, request)
                        .await
                        .map_err(component)
                }
                ("dsh.terminals", "kill") => {
                    let owner = required(&arguments, 0)?;
                    let id = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let reason = serde_json::from_value(required(&arguments, 2)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let service =
                        kernel
                            .service::<DshTerminalsService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.terminals is not assembled")
                            })?;
                    let killed = DshTerminalsService::bind(&service)
                        .kill(owner, id, reason)
                        .await
                        .map_err(component)?;
                    Ok(Value::Bool(killed))
                }
                ("dsh.terminals", "list") => {
                    let owner = required(&arguments, 0)?;
                    let service =
                        kernel
                            .service::<DshTerminalsService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.terminals is not assembled")
                            })?;
                    DshTerminalsService::bind(&service)
                        .list(owner)
                        .await
                        .map_err(component)
                }
                ("dsh.workingDirectory", "ensure") => {
                    let agent = required(&arguments, 0)?;
                    let signal = optional(&arguments, 1);
                    let service = kernel
                        .service::<DshWorkingDirectoryService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.workingDirectory is not assembled",
                            )
                        })?;
                    let directory = DshWorkingDirectoryService::bind(&service)
                        .ensure(agent, signal)
                        .await
                        .map_err(component)?;
                    Ok(Value::String(directory))
                }
                _ => Err(failure("unsupported", "unknown DSH contract method")),
            }
        })
    }
}
