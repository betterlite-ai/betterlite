use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{Method, StatusCode, request::Parts};
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::core_settings::CoreSettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::eval_create_list::DEFAULT_EVALS_PROVIDER;
use betterlite_core::api::eval_create_list::config::EvalsConfigs;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::evals::openai::OpenAiEvalsConfig;
use betterlite_openai::openai_base_config::Object;

use self::failure::CallError;
use super::anthropic_messages_routes::key::MessagesKey;
use super::eval_call_route::{EvalCallKind, EvalCallRoute};
use super::vector_file_routes::failure::internal_error;
use super::vector_management_read::caller::CallerView;
use super::vector_management_read::query::QueryError;
use crate::auth::auth_identity::AuthContext;
use crate::error_body::{json_error, unauthenticated};
use crate::middleware::request_size_limit::SizeLimitLayer;
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::route_hooks::{during_call_hook, post_call_success_hook};
use crate::state::ServerState;

mod failure;
mod reply;
mod sdk;
mod tests;

const VERSION: &str = env!("CARGO_PKG_VERSION");

struct Routes {
    server: Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    routing: Arc<EvalCallRoute>,
    configs: EvalsConfigs,
    core: CoreSettings,
}

pub fn routes(
    server: &Arc<ServerState>,
    step: Arc<dyn PreCall<UserAPIKeyAuth>>,
    routing: Arc<EvalCallRoute>,
) -> Router {
    let sections = &server.config.sections;
    let settings = &sections.resource_sdk_settings;
    let limit = SizeLimitLayer::from_settings(&sections.request_size_limit)
        .and_then(|layer| usize::try_from(layer.max_bytes).ok())
        .unwrap_or_else(|| ApiLimits::default().max_json_bytes);
    let openai = OpenAiEvalsConfig {
        api_key: settings.api_key.clone(),
        openai_key: settings.openai_key.clone(),
        env_api_key: settings.openai_api_key.clone(),
    };
    let core = CoreSettings {
        request_timeout_seconds: sections.routing_timeouts.global.seconds,
        request_timeout_explicit: sections.routing_timeouts.global.explicitly_set,
        litellm_request_timeout: server.config.litellm_settings.request_timeout,
        model_timeout_overrides: server
            .config
            .model_list
            .iter()
            .map(|entry| entry.litellm_params.timeout)
            .collect(),
    };
    let state = Routes {
        server: Arc::clone(server),
        step,
        routing,
        configs: EvalsConfigs { openai },
        core,
    };
    let read = get(handle).head(|| async { StatusCode::METHOD_NOT_ALLOWED });
    Router::new()
        .route("/v1/evals", read.clone().post(handle))
        .route("/v1/evals/{eval_id}", read)
        .layer(DefaultBodyLimit::max(limit))
        .with_state(Arc::new(state))
}

#[derive(Clone, Copy)]
enum Operation {
    Create,
    List,
    Get,
}

impl Operation {
    const fn kind(self) -> EvalCallKind {
        match self {
            Self::Create => EvalCallKind::CreateEval,
            Self::List => EvalCallKind::ListEvals,
            Self::Get => EvalCallKind::GetEval,
        }
    }
}

struct Call<'request> {
    routes: &'request Routes,
    parts: &'request Parts,
    key: UserAPIKeyAuth,
    view: MessagesKey,
    operation: Operation,
}

async fn handle(
    State(state): State<Arc<Routes>>,
    path: Option<Path<String>>,
    Query(query): Query<BTreeMap<String, String>>,
    parts: Parts,
    body: Bytes,
) -> Response {
    let Some(context) = parts.extensions.get::<AuthContext>() else {
        return unauthenticated();
    };
    let caller = match CallerView::from_principal(&context.principal) {
        Ok(caller) => caller,
        Err(error) => return error.into_response(),
    };
    let Ok(view) = MessagesKey::new(&caller.key) else {
        return internal_error();
    };
    let (operation, data) = match input(&parts, path, query, &body) {
        Ok(fields) => fields,
        Err(response) => return *response,
    };
    let call = Call {
        routes: &state,
        parts: &parts,
        key: caller.key,
        view,
        operation,
    };
    Box::pin(call.process(data)).await
}

fn input(
    parts: &Parts,
    path: Option<Path<String>>,
    mut query: BTreeMap<String, String>,
    body: &[u8],
) -> Result<(Operation, Object), Box<Response>> {
    let mut data = if body.is_empty() {
        Object::new()
    } else {
        serde_json::from_slice(body).map_err(|error| {
            let message = format!(
                "Expected a JSON object at line {} column {}",
                error.line(),
                error.column()
            );
            bad_request(&message)
        })?
    };
    // Only the deployment or proxy configuration may direct a request carrying the proxy's credentials.
    if data.contains_key("api_base") {
        return Err(bad_request("api_base is reserved for server configuration"));
    }
    if let Some(JsonValue::Object(headers)) = data.get("extra_headers")
        && headers.keys().any(|name| name.eq_ignore_ascii_case("host"))
    {
        return Err(bad_request(
            "extra_headers.Host is reserved for server configuration",
        ));
    }
    let operation = if let Some(Path(id)) = path {
        data.insert("eval_id".to_owned(), JsonValue::String(id));
        Operation::Get
    } else if parts.method == Method::POST {
        Operation::Create
    } else {
        pagination(&mut data, &mut query).map_err(|error| Box::new(error.into_response()))?;
        Operation::List
    };
    routing_fields(parts, &mut data, &mut query);
    Ok((operation, data))
}

fn bad_request(message: &str) -> Box<Response> {
    Box::new(json_error(
        StatusCode::BAD_REQUEST,
        message,
        "invalid_request_error",
        "400",
    ))
}

fn pagination(data: &mut Object, query: &mut BTreeMap<String, String>) -> Result<(), QueryError> {
    let limit = query
        .get("limit")
        .map_or(Ok(20_i64), |raw| raw.trim().parse())
        .map_err(|source| QueryError::NotAnInteger {
            name: "limit",
            source,
        })?;
    data.entry("limit")
        .or_insert_with(|| JsonValue::from(limit));
    for field in ["after", "before", "order", "order_by"] {
        if let Some(value) = query.remove(field) {
            data.entry(field).or_insert(JsonValue::String(value));
        }
    }
    Ok(())
}

fn routing_fields(parts: &Parts, data: &mut Object, query: &mut BTreeMap<String, String>) {
    data.entry("custom_llm_provider").or_insert_with(|| {
        JsonValue::String(
            query
                .remove("custom_llm_provider")
                .unwrap_or_else(|| DEFAULT_EVALS_PROVIDER.to_owned()),
        )
    });
    let missing = match data.get("model") {
        None | Some(JsonValue::Null) => true,
        Some(JsonValue::String(name)) => name.is_empty(),
        Some(
            JsonValue::Bool(_) | JsonValue::Number(_) | JsonValue::Array(_) | JsonValue::Object(_),
        ) => false,
    };
    if missing
        && let Some(model) = query
            .get("model")
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .or_else(|| parts.headers.get("x-litellm-model")?.to_str().ok())
            .filter(|value| !value.is_empty())
    {
        data.insert("model".to_owned(), JsonValue::from(model));
    }
}

impl Call<'_> {
    async fn process(&self, data: Object) -> Response {
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        let input = PreCallInput {
            data,
            request: self.parts,
            key: &self.key,
            route_type: self.operation.kind().route_type(),
            version: Some(VERSION),
            model: model.as_deref(),
            skip_guardrails: false,
        };
        let mut prepared = match self.routes.step.pre_call(input).await {
            Ok(output) => output,
            Err(error) => {
                return self
                    .handle_exception(CallError::Admission(error.failure), error.data)
                    .await;
            }
        };
        match Box::pin(self.execute(&mut prepared)).await {
            Ok(response) => response,
            Err(error) => self.handle_exception(error, prepared.data).await,
        }
    }

    async fn execute(&self, prepared: &mut PreCallOutput) -> Result<Response, CallError> {
        let logging = &self.routes.server.shared.proxy_logging;
        let kind = self.operation.kind();
        let route = HookCallType::Unlisted(<&str>::from(kind.route_type()));
        during_call_hook(logging, &mut prepared.data, &self.key, route).await?;
        let data = self
            .routes
            .routing
            .prepare(kind, prepared.data.clone(), self.view.team_id())?;
        let response = Box::pin(
            self.routes
                .invoke(self.operation, data, &mut prepared.logging),
        )
        .await?;
        let body = post_call_success_hook(logging, &mut prepared.data, &self.key, response).await?;
        self.success(prepared, body).await
    }
}
