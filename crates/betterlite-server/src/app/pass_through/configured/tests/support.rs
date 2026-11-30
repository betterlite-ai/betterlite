use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use betterlite_auth::auth_identity::records::SourceKey;
use betterlite_auth::pass_through_registry::PassThroughRouteType;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::passthrough_policies::query_merge::QueryParameters;
use betterlite_openai::openai_base_config::Object as JsonMap;
use bytes::Bytes;
use indexmap::IndexMap;
use rust_decimal::Decimal;

use crate::app::pass_through::configured::matching::{RouteMatch, match_route};
use crate::app::pass_through::configured::{
    ConfiguredDispatch, ConfiguredRouteBuilder, configured_fallback,
};
use crate::auth::auth_key_lookup::tests::master_caller;
use crate::guardrails::callback_caps::errors::ProxyException;
use crate::management_effects::wrapper::default_management_auth;
use crate::pass_through_lifecycle::handler::{PassThroughReply, ReplyBody};
use crate::pass_through_lifecycle::request_prep::types::{IncomingRequest, PassThroughArgs};
use crate::passthrough::route_registration::{
    PassThroughRoutes, PassthroughParams, RouteSpec, SharedPassThroughRoutes, add_exact_path_route,
    add_subpath_route,
};
use crate::passthrough_route_factory::ports::{CompletionService, PassThroughRelay};
use crate::passthrough_route_factory::testing::Scripted;
use crate::passthrough_route_factory::{
    EndpointDeps, FactoryParts, PassThroughEndpoint, PassThroughRouteParams, create_endpoint,
};
use crate::pre_call::rewrites::CliOverrides;
use crate::proxy_config_state::state::ProxyConfigState;

pub(crate) const TARGET: &str = "https://upstream.example/base";

pub(crate) struct Spec {
    pub(crate) id: &'static str,
    pub(crate) path: &'static str,
    pub(crate) methods: &'static [&'static str],
    pub(crate) params: PassthroughParams,
    pub(crate) config: Option<&'static str>,
}

pub(crate) struct Harness {
    pub(crate) routes: SharedPassThroughRoutes,
    pub(crate) relay: Arc<Relay>,
    pub(crate) builder: Arc<RecordingBuilder>,
    pub(crate) dispatch: ConfiguredDispatch,
}

pub(crate) fn shared() -> SharedPassThroughRoutes {
    Arc::new(Mutex::new(PassThroughRoutes::default()))
}

pub(crate) fn harness() -> Harness {
    let routes = shared();
    let relay = Relay::new(&routes);
    let builder = Arc::new(RecordingBuilder {
        relay: Arc::clone(&relay),
        seen: Mutex::new(Vec::new()),
    });
    let route_builder = Arc::clone(&builder);
    let dispatch = ConfiguredDispatch {
        builder: route_builder,
        routes: Arc::clone(&routes),
    };
    Harness {
        routes,
        relay,
        builder,
        dispatch,
    }
}

pub(crate) fn params(target: &str) -> PassthroughParams {
    PassthroughParams {
        target: target.to_owned(),
        custom_headers: None,
        forward_headers: None,
        merge_query_params: None,
        default_query_params: None,
        cost_per_request: None,
        guardrails: None,
        timeout: None,
        config_file_path: None,
    }
}

pub(crate) fn spec(path: &'static str, methods: &'static [&'static str]) -> Spec {
    Spec {
        id: "endpoint",
        path,
        methods,
        params: params(TARGET),
        config: None,
    }
}

// every per-endpoint setting B3616 stores, so a test sees each one reach its destination
pub(crate) fn stored_params() -> PassthroughParams {
    let mut stored = params("https://upstream.example/v1");
    stored.custom_headers = Some(json_object(r#"{"x-api-key": "secret"}"#));
    stored.forward_headers = Some(true);
    stored.merge_query_params = Some(true);
    stored.default_query_params = Some(json_object(
        r#"{"api-version": "2024-10-01", "tag": ["a", "b"]}"#,
    ));
    stored.cost_per_request = Some(Decimal::from(7_i32));
    stored.guardrails = Some(json_object(r#"{"pii": true}"#));
    stored.timeout = Some(2.5);
    stored
}

pub(crate) fn stored_spec() -> Spec {
    let mut configured = spec("/relay", &["POST"]);
    configured.params = stored_params();
    configured.config = Some("/etc/litellm/config.yaml");
    configured
}

pub(crate) fn install(
    routes: &SharedPassThroughRoutes,
    spec: Spec,
    route_type: PassThroughRouteType,
) {
    let Spec {
        id,
        path,
        methods,
        params: configured,
        config,
    } = spec;
    let method_names: Vec<String> = methods.iter().map(|method| (*method).to_owned()).collect();
    let route = RouteSpec {
        endpoint_id: id,
        path,
        methods: &method_names,
        auth: false,
        params: &configured,
    };
    match route_type {
        PassThroughRouteType::Exact => add_exact_path_route(routes, &route, config),
        PassThroughRouteType::Subpath => add_subpath_route(routes, &route, config),
    }
}

// B8520's remove: the registry entries and their params go, the table route stays
pub(crate) fn remove(routes: &SharedPassThroughRoutes, endpoint_id: &str) {
    let mut state = routes.lock().unwrap_or_else(PoisonError::into_inner);
    let removed: Vec<String> = state
        .registry
        .registrations
        .iter()
        .filter(|(_key, metadata)| metadata.endpoint_id == endpoint_id)
        .map(|(key, _metadata)| key.clone())
        .collect();
    state
        .registry
        .registrations
        .retain(|(_key, metadata)| metadata.endpoint_id != endpoint_id);
    for key in removed {
        state.endpoints.remove(&key);
    }
}

pub(crate) fn forget_params(routes: &SharedPassThroughRoutes) {
    routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .endpoints
        .clear();
}

pub(crate) fn set_root_path(routes: &SharedPassThroughRoutes, root: &str) {
    routes
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .registry
        .root_path = root.to_owned();
}

pub(crate) fn matched(routes: &SharedPassThroughRoutes, path: &str, method: &str) -> RouteMatch {
    let guard = routes.lock().unwrap_or_else(PoisonError::into_inner);
    match_route(&guard, path, method)
}

pub(crate) async fn call(harness: &Harness, request: Request) -> Response {
    configured_fallback(State(harness.dispatch.clone()), request).await
}

pub(crate) fn request(method: &str, uri: &str) -> Request {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json");
    builder.body(Body::from("{}")).unwrap()
}

pub(crate) async fn body_text(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

pub(crate) fn header_text(response: &Response, name: &str) -> String {
    response
        .headers()
        .get(name)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

pub(crate) fn key() -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    fields.insert("api_key".to_owned(), JsonData::String("sk-pass".to_owned()));
    fields.insert("user_id".to_owned(), JsonData::String("user-1".to_owned()));
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

pub(crate) fn with_key(mut request: Request, key: UserAPIKeyAuth) -> Request {
    let mut context = master_caller();
    context.principal.source_key = SourceKey(Some(key));
    request.extensions_mut().insert(context);
    request
}

pub(crate) fn serialized(key: &UserAPIKeyAuth) -> String {
    serde_json::to_string(key).unwrap()
}

pub(crate) fn default_serialized() -> String {
    serde_json::to_string(&default_management_auth(None).unwrap()).unwrap()
}

pub(crate) fn json_object(text: &str) -> JsonObject {
    serde_json::from_str(text).unwrap()
}

pub(crate) fn reply(status: u16, headers: &[(&str, &str)], body: &'static str) -> PassThroughReply {
    let mut map = IndexMap::new();
    for (name, value) in headers {
        map.insert((*name).to_owned(), (*value).to_owned());
    }
    PassThroughReply {
        status,
        headers: map,
        body: ReplyBody::Bytes(Bytes::from_static(body.as_bytes())),
    }
}

pub(crate) struct Relayed {
    pub(crate) args: PassThroughArgs,
    pub(crate) auth: String,
}

pub(crate) struct RelayState {
    pub(crate) routes: Option<SharedPassThroughRoutes>,
    pub(crate) relayed: Vec<Relayed>,
    pub(crate) lock_free: Vec<bool>,
    pub(crate) reply: Option<PassThroughReply>,
    pub(crate) failure: Option<ProxyException>,
}

// the handler behind the URL branch: records what B3615 relays and whether the routes lock was free
pub(crate) struct Relay {
    state: Mutex<RelayState>,
}

impl Relay {
    pub(crate) fn new(routes: &SharedPassThroughRoutes) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(RelayState {
                routes: Some(Arc::clone(routes)),
                relayed: Vec::new(),
                lock_free: Vec::new(),
                reply: None,
                failure: None,
            }),
        })
    }

    pub(crate) fn state(&self) -> MutexGuard<'_, RelayState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl PassThroughRelay for Relay {
    async fn relay(
        &self,
        args: &PassThroughArgs,
        _req: &IncomingRequest,
        auth: &UserAPIKeyAuth,
    ) -> Result<PassThroughReply, ProxyException> {
        let mut state = self.state();
        let lock_free = state
            .routes
            .as_ref()
            .is_some_and(|routes| routes.try_lock().is_ok());
        state.lock_free.push(lock_free);
        state.relayed.push(Relayed {
            args: args.clone(),
            auth: serde_json::to_string(auth).unwrap(),
        });
        if let Some(failure) = state.failure.clone() {
            return Err(failure);
        }
        let reply = state.reply.take();
        drop(state);
        Ok(reply.unwrap_or_else(empty_reply))
    }
}

fn empty_reply() -> PassThroughReply {
    PassThroughReply {
        status: 200,
        headers: IndexMap::new(),
        body: ReplyBody::Bytes(Bytes::new()),
    }
}

pub(crate) struct Seen {
    pub(crate) endpoint: String,
    pub(crate) include_subpath: Option<bool>,
    pub(crate) config_file_path: Option<String>,
    pub(crate) is_streaming_request: Option<bool>,
    pub(crate) query_params: Option<usize>,
    pub(crate) custom_llm_provider: Option<String>,
    pub(crate) default_query_params: Option<QueryParameters>,
}

// the factory the fallback builds its endpoint with: records the arguments, then B3615's URL branch
pub(crate) struct RecordingBuilder {
    pub(crate) relay: Arc<Relay>,
    pub(crate) seen: Mutex<Vec<Seen>>,
}

impl ConfiguredRouteBuilder for RecordingBuilder {
    fn build(&self, params: PassThroughRouteParams) -> PassThroughEndpoint {
        let seen = Seen {
            endpoint: params.endpoint.clone(),
            include_subpath: params.include_subpath,
            config_file_path: params.config_file_path.clone(),
            is_streaming_request: params.is_streaming_request,
            query_params: params.query_params.as_ref().map(IndexMap::len),
            custom_llm_provider: params.custom_llm_provider.clone(),
            default_query_params: params.default_query_params.clone(),
        };
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(seen);
        let scripted = Arc::new(Scripted::default());
        let relay = Arc::clone(&self.relay);
        let adapters = Arc::clone(&scripted);
        create_endpoint(
            EndpointDeps {
                relay,
                parts: FactoryParts {
                    completion: completion(&scripted),
                    adapters,
                    sse: scripted,
                    ping_interval_seconds: None,
                },
            },
            params,
        )
    }
}

fn completion(scripted: &Arc<Scripted>) -> Arc<CompletionService> {
    let runtime = Arc::clone(scripted);
    Arc::new(CompletionService {
        runtime,
        general_settings: JsonMap::new(),
        proxy_config: Arc::new(ProxyConfigState::new(PathBuf::from("config.yaml"), false)),
        cli: CliOverrides::default(),
        user_model: None,
        version: None,
        model_alias_map: BTreeMap::new(),
    })
}
