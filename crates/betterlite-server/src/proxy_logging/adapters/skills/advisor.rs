use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::tls::Verification;
use betterlite_core::api::messages_advisor::handler::AdvisorOrchestrationHandler;
use betterlite_core::api::messages_advisor::settings::AdvisorSettings;
use betterlite_core::api::messages_advisor::sub_call::{
    AdvisorRequestIds, AdvisorSubCall, AdvisorSubCalls, status_class,
};
use betterlite_core::api::messages_native_execute::error::{MessagesExecuteError, RaisedException};
use betterlite_core::api::messages_native_execute::seams::MessagesInterceptor;
use betterlite_core::api::messages_native_transform::error::TransformError;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_models::decisions::Json;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use secrecy::ExposeSecret as _;
use subtle::ConstantTimeEq as _;
use uuid::Uuid;

use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome, MessagesRouting};
use crate::messages_call::standalone::standalone_routing;
use crate::messages_call::{CallFailure, MessagesCallError};
use crate::routes::anthropic_messages::gateway::GatewayMessagesDispatch;
use crate::state::ServerState;

pub(super) struct AdvisorPorts {
    pub(super) dispatch: Arc<dyn MessagesDispatch>,
    pub(super) routing: Option<Arc<dyn MessagesRouting>>,
    pub(super) executor: Arc<ChatExecutor>,
}

#[derive(Clone, Copy)]
enum TransportField {
    ApiBase,
    ApiKey,
    Timeout,
}

const FIELD_CHECKS: [(&str, TransportField); 3] = [
    ("api_base", TransportField::ApiBase),
    ("api_key", TransportField::ApiKey),
    ("timeout", TransportField::Timeout),
];

impl AdvisorPorts {
    pub(super) fn transport_conflicts(
        &self,
        data: &JsonMap,
        model: &str,
        specific_deployment: bool,
    ) -> Vec<&'static str> {
        let matching = matching_deployments(
            self.executor.deployments.as_slice(),
            model,
            specific_deployment,
        );
        if matching.is_empty() {
            return Vec::new();
        }
        let mut conflicts = Vec::new();
        for (field_name, field) in FIELD_CHECKS {
            let Some(value) = data.get(field_name) else {
                continue;
            };
            if !value.is_null()
                && matching
                    .iter()
                    .any(|deployment| field_differs(field, deployment, value))
            {
                conflicts.push(field_name);
            }
        }
        conflicts
    }
}

fn matching_deployments<'deployment>(
    deployments: &'deployment [ChatDeployment],
    model: &str,
    specific_deployment: bool,
) -> Vec<&'deployment ChatDeployment> {
    deployments
        .iter()
        .filter(|deployment| matches_model(deployment, model, specific_deployment))
        .collect()
}

fn matches_model(deployment: &ChatDeployment, model: &str, specific_deployment: bool) -> bool {
    if specific_deployment {
        deployment.litellm_model == model
    } else {
        deployment.model_group == model
    }
}

fn field_differs(field: TransportField, deployment: &ChatDeployment, value: &JsonValue) -> bool {
    match field {
        TransportField::ApiBase => value.as_str() != Some(deployment.api_base.as_str()),
        TransportField::ApiKey => api_key_differs(deployment, value),
        TransportField::Timeout => value.as_f64() != Some(deployment.timeout_seconds),
    }
}

fn api_key_differs(deployment: &ChatDeployment, value: &JsonValue) -> bool {
    let Some(configured) = deployment.api_key.as_ref() else {
        return false;
    };
    let Some(supplied) = value.as_str() else {
        return true;
    };
    !bool::from(
        supplied
            .as_bytes()
            .ct_eq(configured.expose_secret().as_bytes()),
    )
}

pub(super) struct AdvisorTransport {
    pub(super) ports: Weak<AdvisorPorts>,
}

pub(super) fn build_ports(state: &ServerState) -> Arc<AdvisorPorts> {
    Arc::new_cyclic(|weak: &Weak<AdvisorPorts>| {
        let transport: Arc<dyn AdvisorSubCalls> = Arc::new(AdvisorTransport {
            ports: Weak::clone(weak),
        });
        let validator = UrlValidator::new(
            SystemResolver,
            &state.config.sections.user_url_policy.user_url_allowed_hosts,
            &Verification::Enabled,
        );
        let ids: AdvisorRequestIds = Arc::new(|| Uuid::new_v4().to_string());
        let advisor: Arc<dyn MessagesInterceptor> = Arc::new(AdvisorOrchestrationHandler {
            settings: AdvisorSettings::from_config(&state.config),
            transports: transport,
            ids,
            url_validation: Arc::new(validator),
        });
        let interceptors: Arc<[Arc<dyn MessagesInterceptor>]> = Arc::from(vec![advisor]);
        let clock = Arc::new(|| chrono::Utc::now().fixed_offset());
        let dispatch: Arc<dyn MessagesDispatch> =
            Arc::new(GatewayMessagesDispatch::new(state, interceptors, clock));
        let executor = Arc::clone(&state.executor);
        let routing = (!state.config.model_list.is_empty()).then(|| {
            standalone_routing(
                "anthropic_messages",
                Arc::clone(&executor),
                Arc::clone(&dispatch),
            )
        });
        AdvisorPorts {
            dispatch,
            routing,
            executor,
        }
    })
}

enum SubCallPath {
    Dispatch,
    Routing,
}

#[async_trait]
impl AdvisorSubCalls for AdvisorTransport {
    fn serves(&self, model: &str) -> bool {
        let Some(ports) = self.ports.upgrade() else {
            return false;
        };
        ports.routing.as_ref().is_some_and(|router| {
            router.is_recognized_model(model) || router.has_default_or_pattern()
        })
    }

    async fn executor(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.forward(&call, SubCallPath::Dispatch).await
    }

    async fn routed(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.forward(&call, SubCallPath::Routing).await
    }

    async fn direct(&self, call: AdvisorSubCall<'_>) -> Result<Json, MessagesExecuteError> {
        self.forward(&call, SubCallPath::Dispatch).await
    }
}

impl AdvisorTransport {
    fn connected(&self) -> Result<Arc<AdvisorPorts>, MessagesExecuteError> {
        self.ports
            .upgrade()
            .ok_or_else(|| unavailable("the advisor transport is detached"))
    }

    async fn forward(
        &self,
        call: &AdvisorSubCall<'_>,
        path: SubCallPath,
    ) -> Result<Json, MessagesExecuteError> {
        let data = call_map(call)?;
        let ports = self.connected()?;
        let outcome = match path {
            SubCallPath::Dispatch => ports.dispatch.dispatch(data).await,
            SubCallPath::Routing => {
                let Some(routing) = ports.routing.as_ref() else {
                    return Err(unavailable("the advisor router is not configured"));
                };
                routing.anthropic_messages(data, false).await
            }
        }
        .map_err(translate_failure)?;
        outcome_json(outcome)
    }
}

fn call_map(call: &AdvisorSubCall<'_>) -> Result<JsonMap, MessagesExecuteError> {
    let encoded = serde_json::to_value(call).map_err(TransformError::from)?;
    let JsonValue::Object(mut data) = encoded else {
        return Err(unavailable(
            "the advisor sub-call did not serialize as a map",
        ));
    };
    if let Some(api_key) = call.api_key {
        data.insert(
            String::from("api_key"),
            JsonValue::String(api_key.expose_secret().to_owned()),
        );
    }
    Ok(data)
}

fn translate_failure(error: MessagesCallError) -> MessagesExecuteError {
    let (class, message, status, param) = match error {
        MessagesCallError::Call(failure) => {
            let CallFailure {
                status,
                message,
                error_type,
                param,
                ..
            } = *failure;
            let class = error_type.unwrap_or_else(|| status_class(status).to_owned());
            (class, message, status, param)
        }
        failed @ (MessagesCallError::Steps(_)
        | MessagesCallError::Context(_)
        | MessagesCallError::Blocked
        | MessagesCallError::MissingModel
        | MessagesCallError::NotFound(_)
        | MessagesCallError::UserConfig) => {
            let status = failed.status();
            let class = status_class(Some(status)).to_owned();
            (class, failed.to_string(), Some(status), None)
        }
    };
    MessagesExecuteError::Raised(Box::new(RaisedException {
        class,
        message,
        status,
        kind: None,
        param,
        code: None,
    }))
}

fn outcome_json(outcome: MessagesOutcome) -> Result<Json, MessagesExecuteError> {
    let body = match outcome {
        MessagesOutcome::Message { body, .. } => body,
        MessagesOutcome::Stream { .. } => {
            return Err(unavailable("the advisor sub-call answered with a stream"));
        }
    };
    let encoded = serde_json::to_string(&body).map_err(TransformError::from)?;
    let parsed = serde_json::from_str(&encoded).map_err(TransformError::from)?;
    Ok(parsed)
}

fn unavailable(message: &str) -> MessagesExecuteError {
    MessagesExecuteError::Raised(Box::new(RaisedException {
        class: "InternalServerError".to_owned(),
        message: message.to_owned(),
        status: Some(500_u16),
        kind: None,
        param: None,
        code: None,
    }))
}
