//! Dedicated routing from worker calls into the committed kernel registry.

use std::sync::Arc;

use kernel::Kernel;
use plugin_sdk::ComponentError;
use serde_json::{Value, json};
use unified_adapter_interop::{BoxFuture, ContractInvoker, InteropError, RoutedCall};

use crate::contracts::{
    ContractDescriptor, DshAgentPreStepService, DshAgentsService, DshAttachmentsService,
    DshFsBytesService, DshFsEventsService, DshFsMutationsService, DshFsService, DshFsStreamService,
    DshLlmService, DshScheduleService, DshSessionProjectionsService, DshSkillsProviderService,
    DshSkillsService, DshSystemPromptService, DshTerminalsService, DshToolRootService,
    DshToolsLookupService, DshToolsResultService, DshToolsService, DshUserQuestionsService,
    DshWebService, DshWorkingDirectoryService,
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

fn call_error(error: kernel::CallError) -> InteropError {
    use kernel::{CallError, ScheduleError};
    match error {
        CallError::Retired => failure("binding_retired", "kernel assembly is retired"),
        CallError::OutsideService => failure(
            "dependency_unavailable",
            "no service is receiving this invocation",
        ),
        CallError::Withdrawn(component) => failure(
            "binding_retired",
            format!("component {component} was withdrawn"),
        ),
        CallError::Unavailable(service) => failure(
            "dependency_unavailable",
            format!("service {service} is unavailable"),
        ),
        CallError::InterfaceMismatch(service) => failure(
            "unsupported",
            format!("different Rust contract for {service}"),
        ),
        CallError::UndeclaredDependency { component, service } => failure(
            "dependency_unavailable",
            format!("{component} did not declare dependency {service}"),
        ),
        CallError::NamedService { name, error } => {
            let mapped = call_error(*error);
            failure(
                mapped.code(),
                format!("{} (service name {name})", mapped.message()),
            )
        }
        CallError::ScopeCallLimit(limit) => failure(
            "queue_full",
            format!("the scope reached its concurrent service call limit of {limit}"),
        ),
        CallError::KernelCallLimit(limit) => failure(
            "queue_full",
            format!("the kernel reached its concurrent service call limit of {limit}"),
        ),
        CallError::Scheduling(error) => match error {
            ScheduleError::WouldDeadlock => failure("would_deadlock", "scheduling would deadlock"),
            ScheduleError::DeadlineExceeded => {
                failure("deadline_exceeded", "schedule deadline exceeded")
            }
            ScheduleError::Cancelled => failure("cancelled", "schedule cancelled"),
            ScheduleError::PermissionDenied => {
                failure("permission_denied", "schedule permission denied")
            }
            ScheduleError::QueueFull | ScheduleError::Busy => {
                failure("queue_full", "schedule queue is full")
            }
            ScheduleError::Unsupported => failure("unsupported", "unsupported schedule operation"),
            ScheduleError::InvalidConfiguration => {
                failure("invalid_request", "invalid schedule configuration")
            }
            other => failure("internal", other.to_string()),
        },
        other => failure("internal", other.to_string()),
    }
}

fn component(error: ComponentError) -> InteropError {
    match error.downcast::<InteropError>() {
        Ok(error) => *error,
        Err(error) => match error.downcast::<kernel::CallError>() {
            Ok(error) => call_error(*error),
            Err(error) => failure("internal", error.to_string()),
        },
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
                ("dsh.fs", "listDir") => {
                    let target = required(&arguments, 0)?;
                    let signal = optional(&arguments, 1);
                    let service = kernel.service::<DshFsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs is not assembled")
                    })?;
                    DshFsService::bind(&service)
                        .list_dir(target, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.fs", "lstat") => {
                    let path = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let options = optional(&arguments, 1).unwrap_or_else(|| json!({}));
                    let signal = optional(&arguments, 2);
                    let service = kernel.service::<DshFsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs is not assembled")
                    })?;
                    DshFsService::bind(&service)
                        .lstat(path, options, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.mutations", "writeText") => {
                    let target = required(&arguments, 0)?;
                    let content = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let expected = optional(&arguments, 2);
                    let signal = optional(&arguments, 3);
                    let sandbox_policy = optional(&arguments, 4);
                    let service =
                        kernel
                            .service::<DshFsMutationsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.fs.mutations is not assembled",
                                )
                            })?;
                    DshFsMutationsService::bind(&service)
                        .write_text(target, content, expected, signal, sandbox_policy)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.mutations", "editText") => {
                    let target = required(&arguments, 0)?;
                    let edit = required(&arguments, 1)?;
                    let expected = optional(&arguments, 2);
                    let signal = optional(&arguments, 3);
                    let sandbox_policy = optional(&arguments, 4);
                    let service =
                        kernel
                            .service::<DshFsMutationsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.fs.mutations is not assembled",
                                )
                            })?;
                    DshFsMutationsService::bind(&service)
                        .edit_text(target, edit, expected, signal, sandbox_policy)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.mutations", "patchText") => {
                    let target = required(&arguments, 0)?;
                    let hunks = required(&arguments, 1)?;
                    let expected = optional(&arguments, 2);
                    let signal = optional(&arguments, 3);
                    let sandbox_policy = optional(&arguments, 4);
                    let service =
                        kernel
                            .service::<DshFsMutationsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.fs.mutations is not assembled",
                                )
                            })?;
                    DshFsMutationsService::bind(&service)
                        .patch_text(target, hunks, expected, signal, sandbox_policy)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.mutations", "deleteFile") => {
                    let target = required(&arguments, 0)?;
                    let expected = optional(&arguments, 1);
                    let signal = optional(&arguments, 2);
                    let sandbox_policy = optional(&arguments, 3);
                    let service =
                        kernel
                            .service::<DshFsMutationsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.fs.mutations is not assembled",
                                )
                            })?;
                    DshFsMutationsService::bind(&service)
                        .delete_file(target, expected, signal, sandbox_policy)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.mutations", "moveFile") => {
                    let source = required(&arguments, 0)?;
                    let destination = required(&arguments, 1)?;
                    let options = optional(&arguments, 2).unwrap_or_else(|| json!({}));
                    let signal = optional(&arguments, 3);
                    let sandbox_policy = optional(&arguments, 4);
                    let service =
                        kernel
                            .service::<DshFsMutationsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.fs.mutations is not assembled",
                                )
                            })?;
                    DshFsMutationsService::bind(&service)
                        .move_file(source, destination, options, signal, sandbox_policy)
                        .await
                        .map_err(component)
                }
                (
                    "dsh.fs.events",
                    method @ ("observed" | "subscribeObserved" | "writeIntent" | "editIntent"
                    | "deleteIntent"),
                ) => {
                    let target = required(&arguments, 0)?;
                    let service =
                        kernel
                            .service::<DshFsEventsService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.fs.events is not assembled")
                            })?;
                    let service = DshFsEventsService::bind(&service);
                    if method == "observed" {
                        let observation = required(&arguments, 1)?;
                        service
                            .observed(target, observation, optional(&arguments, 2))
                            .await
                    } else if method == "subscribeObserved" {
                        service.subscribe_observed(target).await
                    } else {
                        let actor = optional(&arguments, 1);
                        let next = required(&arguments, 2)?;
                        match method {
                            "writeIntent" => service.write_intent(target, actor, next).await,
                            "editIntent" => service.edit_intent(target, actor, next).await,
                            _ => service.delete_intent(target, actor, next).await,
                        }
                    }
                    .map_err(component)
                }
                ("dsh.fs.stream", "streamText") => {
                    let target = required(&arguments, 0)?;
                    let signal = optional(&arguments, 1);
                    let service =
                        kernel
                            .service::<DshFsStreamService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.fs.stream is not assembled")
                            })?;
                    DshFsStreamService::bind(&service)
                        .stream_text(target, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.stream", "next") => {
                    let id = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let service =
                        kernel
                            .service::<DshFsStreamService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.fs.stream is not assembled")
                            })?;
                    DshFsStreamService::bind(&service)
                        .next(id)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.stream", "close") => {
                    let id = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let service =
                        kernel
                            .service::<DshFsStreamService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.fs.stream is not assembled")
                            })?;
                    DshFsStreamService::bind(&service)
                        .close(id)
                        .await
                        .map_err(component)
                }
                ("dsh.fs.bytes", "readBytes") => {
                    let target = required(&arguments, 0)?;
                    let signal = optional(&arguments, 1);
                    let max_bytes: u64 = serde_json::from_value(required(&arguments, 2)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    if max_bytes == 0 {
                        return Err(failure("invalid_request", "maxBytes must be positive"));
                    }
                    let service = kernel.service::<DshFsBytesService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.fs.bytes is not assembled")
                    })?;
                    let encoded = DshFsBytesService::bind(&service)
                        .read_bytes(target, signal, max_bytes)
                        .await
                        .map_err(component)?;
                    Ok(Value::String(encoded))
                }
                ("dsh.attachments", "imageLimits") => {
                    let service =
                        kernel
                            .service::<DshAttachmentsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.attachments is not assembled",
                                )
                            })?;
                    DshAttachmentsService::bind(&service)
                        .image_limits()
                        .await
                        .map_err(component)
                }
                ("dsh.attachments", "saveImage") => {
                    let input = required(&arguments, 0)?;
                    let service =
                        kernel
                            .service::<DshAttachmentsService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.attachments is not assembled",
                                )
                            })?;
                    DshAttachmentsService::bind(&service)
                        .save_image(input)
                        .await
                        .map_err(component)
                }
                ("dsh.llm", "resolveModelInfo") => {
                    let provider: String = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let model: String = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let signal = optional(&arguments, 2);
                    let service = kernel.service::<DshLlmService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.llm is not assembled")
                    })?;
                    DshLlmService::bind(&service)
                        .resolve_model_info(provider, model, signal)
                        .await
                        .map_err(component)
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
                ("dsh.tools.lookup", "get") => {
                    let name = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let tool_scope = optional(&arguments, 1);
                    let service =
                        kernel
                            .service::<DshToolsLookupService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.tools.lookup is not assembled",
                                )
                            })?;
                    DshToolsLookupService::bind(&service)
                        .get(name, tool_scope)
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
                ("dsh.schedule", "deliveryLimits") => {
                    let service =
                        kernel
                            .service::<DshScheduleService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.schedule is not assembled")
                            })?;
                    DshScheduleService::bind(&service)
                        .delivery_limits()
                        .await
                        .map_err(component)
                }
                ("dsh.schedule", "create") => {
                    let request = required(&arguments, 0)?;
                    let session_id = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let signal = optional(&arguments, 2);
                    let service =
                        kernel
                            .service::<DshScheduleService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.schedule is not assembled")
                            })?;
                    DshScheduleService::bind(&service)
                        .create(request, session_id, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.schedule", "list") => {
                    let request = optional(&arguments, 0).unwrap_or_else(|| json!({}));
                    let service =
                        kernel
                            .service::<DshScheduleService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.schedule is not assembled")
                            })?;
                    DshScheduleService::bind(&service)
                        .list(request)
                        .await
                        .map_err(component)
                }
                ("dsh.schedule", "view") => {
                    let request = required(&arguments, 0)?;
                    let service =
                        kernel
                            .service::<DshScheduleService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.schedule is not assembled")
                            })?;
                    DshScheduleService::bind(&service)
                        .view(request)
                        .await
                        .map_err(component)
                }
                ("dsh.schedule", "edit") => {
                    let request = required(&arguments, 0)?;
                    let session_id = serde_json::from_value(required(&arguments, 1)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let signal = optional(&arguments, 2);
                    let service =
                        kernel
                            .service::<DshScheduleService>(&scope)
                            .ok_or_else(|| {
                                failure("dependency_unavailable", "dsh.schedule is not assembled")
                            })?;
                    DshScheduleService::bind(&service)
                        .edit(request, session_id, signal)
                        .await
                        .map_err(component)
                }
                ("dsh.web", "registerFetchProvider") => {
                    let provider = required(&arguments, 0)?;
                    let service = kernel.service::<DshWebService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.web is not assembled")
                    })?;
                    DshWebService::bind(&service)
                        .register_fetch_provider(provider)
                        .await
                        .map_err(component)
                }
                ("dsh.sessionProjections", "register") => {
                    let definition = required(&arguments, 0)?;
                    let service = kernel
                        .service::<DshSessionProjectionsService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.sessionProjections is not assembled",
                            )
                        })?;
                    let token = DshSessionProjectionsService::bind(&service)
                        .register(definition)
                        .await
                        .map_err(component)?;
                    Ok(Value::String(token))
                }
                ("dsh.sessionProjections", "ready" | "dispose") => {
                    let token = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let service = kernel
                        .service::<DshSessionProjectionsService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.sessionProjections is not assembled",
                            )
                        })?;
                    let final_dispose = if method == "dispose" {
                        match optional(&arguments, 1) {
                            None => false,
                            Some(value) => {
                                let object = value.as_object().ok_or_else(|| {
                                    failure(
                                        "invalid_request",
                                        "sessionProjections.dispose options must be an object",
                                    )
                                })?;
                                if object.len() > 1 || object.keys().any(|key| key != "final") {
                                    return Err(failure(
                                        "invalid_request",
                                        "unsupported sessionProjections.dispose option",
                                    ));
                                }
                                match object.get("final") {
                                    None => false,
                                    Some(Value::Bool(final_flag)) => *final_flag,
                                    _ => {
                                        return Err(failure(
                                            "invalid_request",
                                            "sessionProjections.dispose final must be a boolean",
                                        ));
                                    }
                                }
                            }
                        }
                    } else {
                        false
                    };
                    let service = DshSessionProjectionsService::bind(&service);
                    if method == "ready" {
                        service.ready(token).await.map_err(component)
                    } else {
                        service
                            .dispose(token, final_dispose)
                            .await
                            .map_err(component)
                    }
                }
                ("dsh.agent.preStep", "subscribe") => {
                    let listener = required(&arguments, 0)?;
                    let options = optional(&arguments, 1);
                    let service = kernel
                        .service::<DshAgentPreStepService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.agent.preStep is not assembled",
                            )
                        })?;
                    DshAgentPreStepService::bind(&service)
                        .subscribe(listener, options)
                        .await
                        .map_err(component)
                }
                ("dsh.skills.provider", "registerProvider") => {
                    let factory = required(&arguments, 0)?;
                    let service = kernel
                        .service::<DshSkillsProviderService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.skills.provider is not assembled",
                            )
                        })?;
                    DshSkillsProviderService::bind(&service)
                        .register_provider(factory)
                        .await
                        .map_err(component)
                }
                ("dsh.skills", "list") => {
                    let options = optional(&arguments, 0).unwrap_or_else(|| json!({}));
                    let service = kernel.service::<DshSkillsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.skills is not assembled")
                    })?;
                    DshSkillsService::bind(&service)
                        .list(options)
                        .await
                        .map_err(component)
                }
                ("dsh.skills", "get") => {
                    let name = serde_json::from_value(required(&arguments, 0)?)
                        .map_err(|error| failure("invalid_request", error.to_string()))?;
                    let options = optional(&arguments, 1).unwrap_or_else(|| json!({}));
                    let service = kernel.service::<DshSkillsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.skills is not assembled")
                    })?;
                    DshSkillsService::bind(&service)
                        .get(name, options)
                        .await
                        .map_err(component)
                }
                ("dsh.skills", "snapshot") => {
                    let options = optional(&arguments, 0).unwrap_or_else(|| json!({}));
                    let service = kernel.service::<DshSkillsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.skills is not assembled")
                    })?;
                    DshSkillsService::bind(&service)
                        .snapshot(options)
                        .await
                        .map_err(component)
                }
                ("dsh.userQuestions", "ask") => {
                    let request = required(&arguments, 0)?;
                    let service = kernel
                        .service::<DshUserQuestionsService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.userQuestions is not assembled",
                            )
                        })?;
                    DshUserQuestionsService::bind(&service)
                        .ask(request)
                        .await
                        .map_err(component)
                }
                ("dsh.userQuestions", "askTimed") => {
                    let request = required(&arguments, 0)?;
                    let call_id = required(&arguments, 1)?;
                    let timeout_ms = required(&arguments, 2)?;
                    let service = kernel
                        .service::<DshUserQuestionsService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.userQuestions is not assembled",
                            )
                        })?;
                    DshUserQuestionsService::bind(&service)
                        .ask_timed(request, call_id, timeout_ms)
                        .await
                        .map_err(component)
                }
                ("dsh.tools.result", "subscribe") => {
                    let listener = required(&arguments, 0)?;
                    let service =
                        kernel
                            .service::<DshToolsResultService>(&scope)
                            .ok_or_else(|| {
                                failure(
                                    "dependency_unavailable",
                                    "dsh.tools.result is not assembled",
                                )
                            })?;
                    DshToolsResultService::bind(&service)
                        .subscribe(listener)
                        .await
                        .map_err(component)
                }
                ("dsh.agents", "turnBoundaryOf") => {
                    let session = required(&arguments, 0)?;
                    let service = kernel.service::<DshAgentsService>(&scope).ok_or_else(|| {
                        failure("dependency_unavailable", "dsh.agents is not assembled")
                    })?;
                    DshAgentsService::bind(&service)
                        .turn_boundary_of(session)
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
                ("dsh.workingDirectory", "host") => {
                    let session = required(&arguments, 0)?;
                    let service = kernel
                        .service::<DshWorkingDirectoryService>(&scope)
                        .ok_or_else(|| {
                            failure(
                                "dependency_unavailable",
                                "dsh.workingDirectory is not assembled",
                            )
                        })?;
                    DshWorkingDirectoryService::bind(&service)
                        .host(session)
                        .await
                        .map_err(component)
                }
                _ => Err(failure("unsupported", "unknown DSH contract method")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mapped(error: kernel::CallError) -> InteropError {
        component(Box::new(error))
    }

    #[test]
    fn kernel_call_errors_map_to_stable_protocol_codes() {
        assert_eq!(mapped(kernel::CallError::Retired).code(), "binding_retired");
        assert_eq!(
            mapped(kernel::CallError::Unavailable(kernel::ServiceId {
                name: "dsh.fs",
                major: 1,
            }))
            .code(),
            "dependency_unavailable"
        );
        assert_eq!(
            mapped(kernel::CallError::Scheduling(
                kernel::ScheduleError::WouldDeadlock
            ))
            .code(),
            "would_deadlock"
        );
        assert_eq!(
            mapped(kernel::CallError::Scheduling(
                kernel::ScheduleError::DeadlineExceeded
            ))
            .code(),
            "deadline_exceeded"
        );
        assert_eq!(
            mapped(kernel::CallError::Scheduling(
                kernel::ScheduleError::QueueFull
            ))
            .code(),
            "queue_full"
        );
        assert_eq!(
            mapped(kernel::CallError::NamedService {
                name: "dsh.fs",
                error: Box::new(kernel::CallError::Retired),
            })
            .code(),
            "binding_retired"
        );
        assert_eq!(
            mapped(kernel::CallError::AsyncTaskExecutorUnavailable).code(),
            "internal"
        );
    }
}
