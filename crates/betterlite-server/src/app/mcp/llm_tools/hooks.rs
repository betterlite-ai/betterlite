use super::execution::transport;
use crate::guardrails::callback_caps::errors::{ProxyHookError as Hook, SensitiveRouteError};
use betterlite_core::api::responses_mcp_execute::error::ExecuteError as Failure;
use betterlite_mcp::{
    outbound_credentials::adapter::errors::raise_public, rest_access::error::RestAccessError,
};
use betterlite_server_mcp::mcp::{
    managed_openapi::ManagedOpenApiError,
    ops_execution::logging::LogError,
    tool_call::error::{CallError, DispatchError},
    tool_precheck::error::{CheckError, PreCheckError},
    upstream_auth::AuthError,
};
use std::collections::BTreeMap;

pub(super) fn log_error(error: LogError) -> Failure {
    match error {
        LogError::Guardrail(cause) => rejected(cause),
        LogError::Failed(_) | LogError::Cancelled => Failure::Logging,
    }
}
pub(super) fn rejected(error: Hook) -> Failure {
    let name = |value: Option<String>| value.unwrap_or_else(|| "MCP".to_owned());
    match error {
        Hook::Http { status, .. } | Hook::Provider { status, .. } => Failure::Http { status },
        Hook::Proxy(exception) => Failure::Http {
            status: exception.code.parse().unwrap_or(500),
        },
        Hook::GuardrailRaised { guardrail_name, .. } => Failure::Guardrail {
            guardrail: name(guardrail_name),
        },
        Hook::SensitiveDataRoute(route) => Failure::Pii {
            guardrail: name(route.guardrail_name),
            entity: route
                .detection_info
                .get("entity_type")
                .and_then(|value| value.as_str())
                .unwrap_or("PII")
                .to_owned(),
        },
        Hook::ModifyResponse(response) => Failure::Guardrail {
            guardrail: name(response.guardrail_name),
        },
        Hook::RejectedRequest { .. } => Failure::Guardrail {
            guardrail: name(None),
        },
        Hook::Other(_) => transport(error),
    }
}
pub(super) fn dispatch_error(error: DispatchError<RestAccessError>) -> Failure {
    match error {
        DispatchError::Call(CallError::Hook(hook) | CallError::Check(CheckError::Hooks(hook)))
        | DispatchError::Precheck(PreCheckError::Check(CheckError::Hooks(hook))) => rejected(hook),
        DispatchError::Call(
            CallError::UpstreamAuth { status, .. }
            | CallError::OpenApi(ManagedOpenApiError::UpstreamAuth { status, .. }),
        ) => Failure::Http { status },
        DispatchError::Call(CallError::Client(client)) => Failure::Http {
            status: client.response().status_code,
        },
        DispatchError::Call(CallError::Spec(source) | CallError::Auth(AuthError::Spec(source))) => {
            Failure::Http {
                status: raise_public(&source).status_code,
            }
        }
        DispatchError::Precheck(check) => match check.denial() {
            Some(denied) => Failure::Http {
                status: denied.status,
            },
            None => transport(check),
        },
        DispatchError::Call(CallError::Check(CheckError::Denied(denied))) => Failure::Http {
            status: denied.status,
        },
        DispatchError::Call(source) => match source.http_response() {
            Ok(Some(reply)) => Failure::Http {
                status: reply.status,
            },
            Ok(None) | Err(_) => transport(source),
        },
    }
}

fn blocked(guardrail: &str, error: &Failure) -> Hook {
    let guardrail_name = Some(guardrail.to_owned());
    if let Failure::Pii { entity, .. } = error {
        let detected = ("entity_type".to_owned(), serde_json::json!(entity));
        return Hook::SensitiveDataRoute(Box::new(SensitiveRouteError {
            guardrail_name,
            detection_info: BTreeMap::from([detected]),
            session_id: String::new(),
            route_to_model: String::new(),
            sticky_session_routing: false,
        }));
    }
    Hook::GuardrailRaised {
        message: error.to_string(),
        guardrail_name,
        status: 400,
        blocked_content: true,
    }
}

pub(super) fn failure_hook(error: &Failure) -> Hook {
    let status = match error {
        Failure::Http { status } => *status,
        Failure::Timeout { .. } => 504,
        Failure::ArgumentType => 400,
        Failure::UnofferedTool => 403,
        Failure::Pii { guardrail, .. } | Failure::Guardrail { guardrail } => {
            return blocked(guardrail, error);
        }
        Failure::Metadata { .. }
        | Failure::Principal(_)
        | Failure::Limit(_)
        | Failure::Selection(_)
        | Failure::Transport { .. }
        | Failure::Logging => return Hook::Other(error.to_string()),
    };
    let detail = error.to_string();
    Hook::Http { status, detail }
}
