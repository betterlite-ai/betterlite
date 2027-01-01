use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Request as AxumRequest, State, ws::WebSocketUpgrade};
use axum::response::Response;
use betterlite_auth::auth_admission::input::CommonChecksRun;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use betterlite_auth::auth_request_models::RequestedModels;
use betterlite_auth::auth_request_models::catalog::CatalogError;
use betterlite_auth::auth_request_models::sources::{DispatchContext, RequestSnapshot};
use betterlite_auth::entity_model_access::error::EntityModelAccessError;
use betterlite_auth::entity_model_access::resolved::{ResolvedDeps, can_key_call_resolved_model};
use betterlite_auth::key_context::model_access::{
    FallbackRouteProbe, KeyModelAuthorizer, ModelAccess, ProbeDenial, RequestModelSource,
    enforce_model_access,
};
use betterlite_auth::resolved_key::auth::{UserAPIKeyAuth, readers::team_id};
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_ws_auth::Failure;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use bytes::Bytes;
use http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header, request::Parts};

use super::admission::Access;
use super::transport::{Client, dispatch};
use super::{ALIAS, AdmissionError, Call, Gateway, PATH, Services, protocol, scope_path};
use crate::app::inference::router_routing::calls_routing;
use crate::app::inference::router_routing::realtime::request_calls;
use crate::auth::auth_admission::rule::AuthAdmissionRule;
use crate::auth::auth_route_patterns::key_auth::WebSocketBody;
use crate::auth::entity_model_access::EntityModelRule;
use crate::failure_hook::hook::FailureKey;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::MessagesCallError;
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};
use crate::pre_call::step_port::PreCall;
use crate::proxy_logging::state::{FailureCall, route_hooks::post_call_failure_hook};
use crate::state::ServerState;
use betterlite_auth::auth_errors::conversion::other_message_exception;

#[derive(Clone)]
pub(super) struct Handshake(pub(super) HeaderMap);

// Key admission normalizes Authorization and removes key protocols. Only this endpoint needs the original offer.
pub(crate) fn retain_headers(request: &mut AxumRequest, path: &str) {
    if matches!(path, PATH | ALIAS) && request.method() == Method::GET {
        let mut headers = request.headers().clone();
        for value in headers.values_mut() {
            value.set_sensitive(true);
        }
        request.extensions_mut().insert(Handshake(headers));
    }
}

pub(crate) async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    mut upgrade: WebSocketUpgrade,
    mut parts: Parts,
) -> Result<Response, StatusCode> {
    let key = parts
        .extensions
        .remove::<UserAPIKeyAuth>()
        .ok_or(StatusCode::FORBIDDEN)?;
    let query = parts
        .extensions
        .remove::<WebSocketBody>()
        .map(|body| body.model);
    if let Some(Handshake(headers)) = parts.extensions.remove::<Handshake>() {
        parts.headers = headers;
    }
    let offers = parts
        .headers
        .get(header::SEC_WEBSOCKET_PROTOCOL)
        .and_then(|value| value.to_str().ok());
    if let Some(name) = protocol(offers) {
        let mut chosen = HeaderValue::from_str(name).map_err(|_invalid| StatusCode::BAD_REQUEST)?;
        chosen.set_sensitive(true);
        upgrade.set_selected_protocol(chosen);
    }
    Ok(upgrade.on_upgrade(move |socket| async move {
        let client = Client::from(socket);
        Box::pin(gateway.session(&client, parts, key, query)).await;
    }))
}

pub(crate) fn gateway(
    server: &Arc<ServerState>,
    pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    managed: Router,
) -> Arc<Gateway> {
    let limits = ApiLimits::default();
    Arc::new(Gateway {
        pre_call,
        access: Access::from(&server.config),
        limits,
        services: Arc::new(Live {
            state: Arc::clone(server),
            managed,
            limits,
        }),
    })
}

struct Live {
    managed: Router,
    state: Arc<ServerState>,
    limits: ApiLimits,
}

#[async_trait]
impl Services for Live {
    async fn authorize(
        &self,
        request: &Request<Bytes>,
        key: &mut UserAPIKeyAuth,
    ) -> Result<(), AdmissionError> {
        let rule = request
            .extensions()
            .get::<Arc<AuthAdmissionRule>>()
            .ok_or(AdmissionError::Unavailable)?;
        let route = scope_path(Some(request.uri().path()));
        let mut body: JsonObject = serde_json::from_slice(request.body())?;
        let source = ModelSource {
            state: &self.state,
            rule: request
                .extensions()
                .get::<Arc<EntityModelRule>>()
                .map(Arc::as_ref),
            route,
        };
        enforce_model_access(ModelAccess {
            token: key,
            request_data: &mut body,
            max_fallbacks: self.state.key_context.max_fallbacks,
            names: rule.names.as_ref(),
            models: &source,
            authorizer: &source,
            probe: &source,
        })
        .await?;
        rule.checks
            .run(CommonChecksRun {
                token: key,
                route,
                method: Some(request.method().as_str()),
                headers: request.headers(),
                query: &JsonObject::new(),
                body: &mut body,
                force_virtual_key_checks: rule.force_virtual_key_checks,
            })
            .await?;
        Ok(())
    }

    async fn route_request(&self, call: &Call<'_>) -> Result<Option<Failure>, Failure> {
        dispatch(&self.state, &self.limits, call, &self.managed).await
    }

    async fn failed(&self, call: &mut Call<'_>, failure: &Failure) {
        let raised = ProxyHookError::Http {
            status: u16::try_from(failure.code()).unwrap_or(500),
            detail: failure.message.clone(),
        };
        let input = FailureCall {
            request_data: &mut call.data,
            error: &raised,
            auth: call.key,
            key: FailureKey {
                request_route: Some(PATH.to_owned()),
                team_id: team_id(call.key).map(str::to_owned),
                logged_key_metadata: Object::new(),
            },
            route: Some(PATH),
            error_type: None,
            traceback: None,
            logging: None,
        };
        let _replacement = post_call_failure_hook(&self.state.shared.proxy_logging, input).await;
    }

    fn log(&self, message: &'static str) {
        tracing::error!("{message}");
    }
}

const ACOMPLETION: &str = "acompletion";

pub(super) struct ModelSource<'request> {
    pub(super) state: &'request Arc<ServerState>,
    pub(super) rule: Option<&'request EntityModelRule>,
    pub(super) route: &'request str,
}

impl RequestModelSource for ModelSource<'_> {
    fn model(&self, request_data: &JsonObject) -> Result<RequestedModels, CatalogError> {
        self.state
            .auth_request_models
            .resolver
            .resolve(&RequestSnapshot {
                route: self.route,
                body: request_data,
                headers: None,
                query: None,
                dispatch: DispatchContext {
                    endpoint_marker: None,
                    path_params: &BTreeSet::new(),
                },
                team_id: self
                    .rule
                    .and_then(|rule| rule.key.as_ref())
                    .and_then(team_id),
            })
    }
}

#[async_trait]
impl KeyModelAuthorizer for ModelSource<'_> {
    async fn authorize(
        &self,
        model: &RequestedModels,
        token: &UserAPIKeyAuth,
    ) -> Result<(), EntityModelAccessError> {
        let context = ModelAccessContext {
            view: self.rule.and_then(|rule| rule.view.as_deref()),
            global_model_aliases: &self.state.config.sections.pre_call.model_alias_map,
            compaction: None,
            provider: self
                .rule
                .and_then(|rule| rule.provider.as_deref())
                .unwrap_or(&UnresolvedProviderInference),
            max_recurse_depth: self.state.auth_model_patterns.max_recurse_depth,
        };
        let admission = self.rule.map(|rule| rule.member_checks.admission(&context));
        let deps = ResolvedDeps {
            teams: self.rule.and_then(|rule| rule.teams.as_deref()),
            projects: self.rule.and_then(|rule| rule.projects.as_deref()),
            admission: admission.as_ref(),
            now: self.rule.map_or(0.0_f64, |rule| (rule.now)()),
        };
        can_key_call_resolved_model(model, token, &context, &deps).await
    }
}

// is_valid_fallback_model: route_request plans an acompletion with a fixed message and the call is never awaited
#[async_trait]
impl FallbackRouteProbe for ModelSource<'_> {
    async fn probe(&self, model: &str) -> Result<(), ProbeDenial> {
        let denied = |message: &str| ProbeDenial(Box::new(other_message_exception(message)));
        let message = Object::from_iter([
            ("role".to_owned(), JsonValue::from("user")),
            ("content".to_owned(), JsonValue::from("Who was Alexander?")),
        ]);
        let data = Object::from_iter([
            ("model".to_owned(), JsonValue::from(model)),
            (
                "messages".to_owned(),
                JsonValue::Array(vec![JsonValue::Object(message)]),
            ),
        ]);
        let shared = &self.state.shared;
        let input = route_input(ACOMPLETION, &data, false, shared.cli.user_model.as_deref());
        let plan = if shared.router_views.current().is_some() {
            let calls = request_calls(self.state)
                .await
                .map_err(|error| denied(&error.to_string()))?;
            let routing = calls_routing(ACOMPLETION, Arc::clone(&shared.router), &calls);
            plan_messages_route(&input, Some(routing.as_ref()))
        } else {
            plan_messages_route(&input, None)
        };
        let refused = match plan {
            MessagesRoute::NotFound => MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                route_endpoint(ACOMPLETION).unwrap_or(ACOMPLETION),
                model,
                true,
            )),
            MessagesRoute::Blocked => MessagesCallError::Blocked,
            MessagesRoute::MissingModel => MessagesCallError::MissingModel,
            MessagesRoute::Router { .. }
            | MessagesRoute::Direct
            | MessagesRoute::UserConfig
            | MessagesRoute::A2aAgent => return Ok(()),
        };
        Err(denied(&refused.to_string()))
    }
}
