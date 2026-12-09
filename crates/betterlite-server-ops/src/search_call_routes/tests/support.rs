#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::auth_resource_grants::search::GrantResult;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::routes::CallType;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, SearchToolParams};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_guardrails::guardrails::callback_caps::errors::{
    HttpException, ModifiedResponseError, ProxyHookError, SensitiveRouteError,
};
use tower::ServiceExt as _;

use crate::search_call_routes::ports::{
    DispatchCall, PreCallCall, PrepareCall, SearchCallState, SearchPipeline, SearchTeamLookup,
    SearchToolChecks, SearchToolSource, SearchToolSourceError,
};
use crate::search_call_routes::routes;

const FAKE_STATE: &str = "the fake state is not poisoned";

pub(crate) const UNAUTHORIZED: &str = r#"{"error":{"message":"the API key is not valid","type":"auth_error","param":"None","code":"401"}}"#;
pub(crate) const INTERNAL: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;
pub(crate) const SOURCE_FAILURE: &str = "the search tools could not be read";

pub(crate) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(crate) fn object(pairs: Vec<(&str, Json)>) -> JsonObject {
    pairs
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect()
}

pub(crate) fn denial(message: &str) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: message.to_owned(),
        error_type: "key_model_access_denied".to_owned(),
        param: Some("search_tool_name".to_owned()),
        code: ExceptionCode::Status(403),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

pub(crate) fn entry(name: &str, provider: Option<&str>) -> SearchToolEntry {
    SearchToolEntry {
        search_tool_id: Some(format!("id-{name}")),
        search_tool_name: Some(name.to_owned()),
        litellm_params: SearchToolParams {
            search_provider: provider.map(str::to_owned),
            api_key: None,
            api_base: None,
            extra: JsonObject::new(),
        },
        search_tool_info: None,
    }
}

pub(crate) fn described(mut entry: SearchToolEntry, description: Json) -> SearchToolEntry {
    entry.search_tool_info = Some(Json::Object(object(vec![("description", description)])));
    entry
}

pub(crate) fn team_metadata() -> JsonData {
    JsonData::Object(BTreeMap::from([(
        "tier".to_owned(),
        JsonData::String("gold".to_owned()),
    )]))
}

pub(crate) fn team_metadata_json() -> Json {
    Json::Object(object(vec![("tier", text("gold"))]))
}

pub(crate) fn key(team_id: Option<&str>, team_metadata: Option<JsonData>) -> UserAPIKeyAuth {
    let mut fields = BTreeMap::new();
    if let Some(id) = team_id {
        fields.insert("team_id".to_owned(), JsonData::String(id.to_owned()));
    }
    if let Some(metadata) = team_metadata {
        fields.insert("team_metadata".to_owned(), metadata);
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key fixture")
}

fn context(key: UserAPIKeyAuth) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: "user-1".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

#[derive(Default)]
pub(crate) struct FakeSource {
    entries: Mutex<Vec<SearchToolEntry>>,
    failing: AtomicBool,
}

impl FakeSource {
    pub(crate) fn set_entries(&self, entries: Vec<SearchToolEntry>) {
        *self.entries.lock().expect(FAKE_STATE) = entries;
    }

    pub(crate) fn fail(&self) {
        self.failing.store(true, Ordering::SeqCst);
    }
}

impl SearchToolSource for FakeSource {
    fn entries(&self) -> Result<Arc<[SearchToolEntry]>, SearchToolSourceError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(SearchToolSourceError {
                message: SOURCE_FAILURE.to_owned(),
            });
        }
        Ok(Arc::from(
            self.entries
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        ))
    }
}

#[derive(Default)]
struct FakeCheck {
    denial: Mutex<Option<ProxyException>>,
    names: Mutex<Vec<String>>,
}

impl FakeCheck {
    fn record_and_answer(&self, name: &str) -> GrantResult {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
        let denial = self.denial.lock().unwrap_or_else(PoisonError::into_inner);
        denial
            .as_ref()
            .map_or(Ok(()), |exception| Err(Box::new(exception.clone())))
    }
}

#[derive(Default)]
pub(crate) struct FakeChecks {
    key: FakeCheck,
    team: FakeCheck,
}

impl FakeChecks {
    pub(crate) fn deny_key(&self, exception: ProxyException) {
        *self.key.denial.lock().expect(FAKE_STATE) = Some(exception);
    }

    pub(crate) fn deny_team(&self, exception: ProxyException) {
        *self.team.denial.lock().expect(FAKE_STATE) = Some(exception);
    }

    pub(crate) fn key_names(&self) -> Vec<String> {
        self.key.names.lock().expect(FAKE_STATE).clone()
    }

    pub(crate) fn team_names(&self) -> Vec<String> {
        self.team.names.lock().expect(FAKE_STATE).clone()
    }
}

impl SearchToolChecks for FakeChecks {
    fn can_key_call_search_tool(&self, name: &str, _key: &UserAPIKeyAuth) -> GrantResult {
        self.key.record_and_answer(name)
    }

    fn can_team_call_search_tool(
        &self,
        name: &str,
        _team: Option<&LiteLLMTeamTable>,
    ) -> GrantResult {
        self.team.record_and_answer(name)
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum TeamReply {
    #[default]
    Found,
    Missing,
    NoDatabase,
}

#[derive(Default)]
pub(crate) struct FakeTeams {
    reply: Mutex<TeamReply>,
    names: Mutex<Vec<String>>,
}

impl FakeTeams {
    pub(crate) fn set_reply(&self, reply: TeamReply) {
        *self.reply.lock().expect(FAKE_STATE) = reply;
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.names.lock().expect(FAKE_STATE).clone()
    }
}

fn team() -> LiteLLMTeamTableCachedObj {
    serde_json::from_str(r#"{"team_id": "team-1"}"#).expect("the team row fixture")
}

#[async_trait]
impl SearchTeamLookup for FakeTeams {
    async fn team_object(
        &self,
        team_id: &str,
    ) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        self.names
            .lock()
            .expect(FAKE_STATE)
            .push(team_id.to_owned());
        let reply = *self.reply.lock().expect(FAKE_STATE);
        match reply {
            TeamReply::Found => Ok(team()),
            TeamReply::Missing => Err(TeamLookupError::TeamNotFound {
                team_id: team_id.to_owned(),
            }),
            TeamReply::NoDatabase => Err(TeamLookupError::NoDatabase),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Stage {
    #[default]
    Prepare,
    PreCall,
    Dispatch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum StageCall {
    Prepare,
    PreCall(CallType),
    Dispatch(CallType, JsonObject),
    Failure,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum FakeFailure {
    #[default]
    Proxy,
    Http,
    Guardrail,
    Rejected,
    Sensitive,
    Modified,
    Other,
}

impl FakeFailure {
    fn error(self) -> ProxyHookError {
        match self {
            Self::Proxy => ProxyHookError::Proxy(Box::new(pipeline_exception())),
            Self::Http => ProxyHookError::Http {
                status: 400,
                detail: "the guardrail blocked the request".to_owned(),
            },
            Self::Guardrail => ProxyHookError::GuardrailRaised {
                message: "the guardrail blocked the request".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                status: 400,
                blocked_content: true,
            },
            Self::Rejected => ProxyHookError::RejectedRequest {
                message: "the guardrail rejected the request".to_owned(),
                model: "search-model".to_owned(),
            },
            Self::Sensitive => ProxyHookError::SensitiveDataRoute(Box::new(SensitiveRouteError {
                session_id: "session-1".to_owned(),
                route_to_model: "safe-model".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                sticky_session_routing: true,
                detection_info: BTreeMap::new(),
            })),
            Self::Modified => ProxyHookError::ModifyResponse(Box::new(ModifiedResponseError {
                message: "the response was replaced".to_owned(),
                model: "search-model".to_owned(),
                guardrail_name: Some("pii".to_owned()),
                detection_info: BTreeMap::new(),
                original_response: None,
            })),
            Self::Other => ProxyHookError::Other("the search failed".to_owned()),
        }
    }
}

fn pipeline_exception() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "the search call failed".to_owned(),
        error_type: "provider_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(500),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

#[derive(Default)]
pub(crate) struct FakePipeline {
    stages: Mutex<Vec<StageCall>>,
    fail_stage: Mutex<Option<Stage>>,
    failure: Mutex<FakeFailure>,
    transformed: Mutex<Option<HttpException>>,
}

impl FakePipeline {
    pub(crate) fn fail_at(&self, stage: Stage, failure: FakeFailure) {
        *self.fail_stage.lock().expect(FAKE_STATE) = Some(stage);
        *self.failure.lock().expect(FAKE_STATE) = failure;
    }

    pub(crate) fn transform(&self, exception: HttpException) {
        *self.transformed.lock().expect(FAKE_STATE) = Some(exception);
    }

    pub(crate) fn stages(&self) -> Vec<StageCall> {
        self.stages.lock().expect(FAKE_STATE).clone()
    }

    pub(crate) fn dispatched(&self) -> Option<JsonObject> {
        self.stages().into_iter().find_map(|call| match call {
            StageCall::Dispatch(_, data) => Some(data),
            StageCall::Prepare | StageCall::PreCall(_) | StageCall::Failure => None,
        })
    }

    fn fail_if(&self, stage: Stage) -> Result<(), ProxyHookError> {
        let configured = *self
            .fail_stage
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if configured != Some(stage) {
            return Ok(());
        }
        Err(self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .error())
    }
}

#[async_trait]
impl SearchPipeline for FakePipeline {
    async fn prepare(&self, _call: PrepareCall<'_>) -> Result<(), ProxyHookError> {
        self.stages
            .lock()
            .expect(FAKE_STATE)
            .push(StageCall::Prepare);
        self.fail_if(Stage::Prepare)
    }

    async fn pre_call(&self, call: PreCallCall<'_>) -> Result<(), ProxyHookError> {
        self.stages
            .lock()
            .expect(FAKE_STATE)
            .push(StageCall::PreCall(call.route_type));
        self.fail_if(Stage::PreCall)
    }

    async fn dispatch(&self, call: DispatchCall<'_>) -> Result<Json, ProxyHookError> {
        let DispatchCall {
            data, route_type, ..
        } = call;
        self.stages
            .lock()
            .expect(FAKE_STATE)
            .push(StageCall::Dispatch(route_type, data.clone()));
        self.fail_if(Stage::Dispatch)?;
        Ok(text("search-result"))
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _data: &mut JsonObject,
        _error: &ProxyHookError,
    ) -> Option<HttpException> {
        self.stages
            .lock()
            .expect(FAKE_STATE)
            .push(StageCall::Failure);
        self.transformed.lock().expect(FAKE_STATE).clone()
    }
}

pub(crate) struct Harness {
    pub(crate) source: Arc<FakeSource>,
    pub(crate) checks: Arc<FakeChecks>,
    pub(crate) teams: Arc<FakeTeams>,
    pub(crate) pipeline: Arc<FakePipeline>,
    key: Option<UserAPIKeyAuth>,
}

impl Default for Harness {
    fn default() -> Self {
        Self {
            source: Arc::new(FakeSource::default()),
            checks: Arc::new(FakeChecks::default()),
            teams: Arc::new(FakeTeams::default()),
            pipeline: Arc::new(FakePipeline::default()),
            key: Some(key(None, None)),
        }
    }
}

impl Harness {
    pub(crate) fn with_key(mut self, key: UserAPIKeyAuth) -> Self {
        self.key = Some(key);
        self
    }

    pub(crate) fn without_key(mut self) -> Self {
        self.key = None;
        self
    }

    pub(crate) async fn send(
        &self,
        method: Method,
        path: &str,
        body: &str,
    ) -> (StatusCode, String) {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .body(Body::from(body.to_owned()))
            .expect("a request");
        if let Some(key) = &self.key {
            request.extensions_mut().insert(context(key.clone()));
        }
        let response = routes(state(self))
            .oneshot(request)
            .await
            .expect("the route answers");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("the body is readable");
        (
            status,
            String::from_utf8(bytes.to_vec()).expect("the body is UTF-8"),
        )
    }
}

fn state(harness: &Harness) -> SearchCallState {
    let source: Arc<dyn SearchToolSource> = Arc::clone(&harness.source);
    let checks: Arc<dyn SearchToolChecks> = Arc::clone(&harness.checks);
    let teams: Arc<dyn SearchTeamLookup> = Arc::clone(&harness.teams);
    let pipeline: Arc<dyn SearchPipeline> = Arc::clone(&harness.pipeline);
    SearchCallState {
        source,
        checks,
        teams,
        pipeline,
    }
}
