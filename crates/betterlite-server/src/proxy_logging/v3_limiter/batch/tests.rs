#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_auth::agent_policy::AgentResponse;
use betterlite_auth::rejection_provider::ProviderResolution;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::sections::dynamic_rate_limit_health;
use betterlite_config::sections::rate_limiter_settings::Settings;
use betterlite_config::sections::resource_sdk_settings::Settings as ConfiguredSettings;
use betterlite_core::api::batch_enqueued_reserve::{BatchEnqueuedTokenScope, ScopeKey};
use betterlite_core::api::batch_input_accounting::error::BatchManagedFileError;
use betterlite_core::api::batch_input_accounting::ports::{
    BatchAccessCheck, BatchFileFetch, BatchFileRequest, BatchFileSource, BatchKeyGrant,
    BatchModelAccess, BatchTeamLookup,
};
use betterlite_core::api::batch_output_usage::tokens::BatchTokenCounter;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::resource_sdk_settings::ResourceSdkSettings;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_error::rate_limit::{ProxyRateLimitError, RateLimitCategory, RateLimitDimension};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::resolution::{ResolutionError, ResolvedModel};
use betterlite_rate_limit::identity_descriptors::agent_registry::AgentPolicyRegistry;
use betterlite_rate_limit::limiter_records::{
    ModelGroupResolver, TagRateLimit, TagRateLimitResolver,
};
use betterlite_rate_limit::pre_call_hook::{PreCallHookError, PreCallHookRequest};
use betterlite_rate_limit::request_scopes::deployment_health::{
    DeploymentHealthError, DeploymentHealthSource, DeploymentRef,
};
use betterlite_rate_limit::request_stash::RequestStashSlot;
use betterlite_rate_limit::token_estimation::output_cap::CapEndpoint;
use betterlite_rate_limit::token_estimation::services::{
    GenAiTranslation, GenAiTranslationRequest, InputTokenCounter, ResponsesInput,
    ResponsesInputRequest, TokenCounterRequest, TranslatedChat,
};
use betterlite_rate_limit::windowed_admission::WindowedAdmissionError;
use betterlite_tokenizer::count::error::CountError;
use betterlite_tokenizer::count::request::TokenRequest;
use serde_json::Number;
use tokio_util::task::TaskTracker;

use super::install::{BatchPorts, install_batch_with_ports};
use super::ports::files::{
    FileSourceError, KeyModelAccess, ProviderFileSource, client_args, optional_text,
};
use crate::proxy_logging::v3_limiter::{
    HookPorts, V3Limiter, V3LimiterInputs, build_limiter, v3_limiter,
};

mod files_tests;
mod inputs_tests;
mod ports_tests;
mod stages_tests;

const FILE: &str = r#"{"custom_id":"c1","body":{"model":"gpt-4o","messages":[{"role":"user","content":"hi"}],"max_tokens":5}}
"#;

struct TestPorts;

impl AgentPolicyRegistry for TestPorts {
    fn agent_by_id(&self, _agent_id: &str) -> Option<AgentResponse> {
        None
    }
}

struct FixedCounter(usize);

#[async_trait::async_trait]
impl BatchTokenCounter for FixedCounter {
    async fn count_tokens(&self, _request: &TokenRequest<'_>) -> Result<usize, CountError> {
        Ok(self.0)
    }
}

#[async_trait::async_trait]
impl DeploymentHealthSource for TestPorts {
    async fn deployments_for_model(
        &self,
        _model: &str,
    ) -> Result<Option<Vec<DeploymentRef>>, DeploymentHealthError> {
        Ok(None)
    }

    async fn failures_this_minute(
        &self,
        _deployment_id: &str,
    ) -> Result<i64, DeploymentHealthError> {
        Ok(0)
    }
}

#[async_trait::async_trait]
impl TagRateLimitResolver for TestPorts {
    async fn resolve(&self, _tag_names: &[String]) -> BTreeMap<String, TagRateLimit> {
        BTreeMap::new()
    }
}

impl GenAiTranslation for TestPorts {
    fn translate_generate_content(
        &self,
        _request: &GenAiTranslationRequest<'_>,
    ) -> Option<TranslatedChat> {
        None
    }
}

impl ResponsesInput for TestPorts {
    fn transform_responses_api_input(&self, _request: &ResponsesInputRequest<'_>) -> Vec<Json> {
        Vec::new()
    }
}

#[async_trait::async_trait]
impl InputTokenCounter for TestPorts {
    async fn count_tokens(&self, _request: &TokenCounterRequest<'_>) -> Option<i64> {
        Some(10_i64)
    }
}

impl ProviderResolution for TestPorts {
    fn resolve(&self, model: &str) -> Result<ResolvedModel, ResolutionError> {
        Err(ResolutionError::MissingProvider {
            model: model.to_owned(),
        })
    }
}

impl ModelGroupResolver for TestPorts {
    fn resolve(&self, _model: &str) -> Option<String> {
        None
    }
}

fn hook_ports() -> HookPorts {
    HookPorts {
        agents: Arc::new(TestPorts),
        health: Arc::new(TestPorts),
        tags: Arc::new(TestPorts),
        translation: Arc::new(TestPorts),
        responses: Arc::new(TestPorts),
        input_tokens: Arc::new(TestPorts),
        native: Arc::new(TestPorts),
        router: None,
        model_groups: Arc::new(TestPorts),
    }
}

fn dual() -> Arc<DualCache<LocalMemoryOps>> {
    let memory = LocalMemoryOps::new(1_024_i64, Arc::new(|| 0.0_f64)).unwrap();
    let settings = DualCacheSettings {
        default_in_memory_ttl: None,
        default_redis_ttl: None,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: 1_000,
        redis_delete_chunk_size: 1_000,
    };
    Arc::new(DualCache::new(Arc::new(memory), None, settings))
}

struct FakeFiles {
    response: BatchFileFetch,
    fetches: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl BatchFileSource for FakeFiles {
    type Error = Infallible;

    async fn fetch(&self, _request: BatchFileRequest<'_>) -> Result<BatchFileFetch, Infallible> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        Ok(self.response.clone())
    }
}

struct AllowAccess;

type AccessResult = Result<BatchAccessCheck, Infallible>;

#[async_trait::async_trait]
impl BatchModelAccess for AllowAccess {
    type Team = ();
    type Error = Infallible;

    fn database_available(&self) -> bool {
        false
    }

    async fn team(&self, _team_id: &str) -> Result<BatchTeamLookup<()>, Infallible> {
        Ok(BatchTeamLookup::Failed)
    }

    async fn team_can_access(&self, _: &str, _: &UserAPIKeyAuth, (): &()) -> AccessResult {
        Ok(BatchAccessCheck::Allowed)
    }

    async fn key_group_grants(
        &self,
        _model: &str,
        _caller: &UserAPIKeyAuth,
        _team: &(),
    ) -> Result<BatchKeyGrant, Infallible> {
        Ok(BatchKeyGrant::Denied)
    }

    async fn member_can_access(&self, _: &str, _: &UserAPIKeyAuth, (): &()) -> AccessResult {
        Ok(BatchAccessCheck::Allowed)
    }

    async fn key_can_call(&self, _: &str, _: &UserAPIKeyAuth) -> AccessResult {
        Ok(BatchAccessCheck::Allowed)
    }
}

fn limiter_inputs(cache: Arc<DualCache<LocalMemoryOps>>) -> V3LimiterInputs {
    V3LimiterInputs {
        settings: Settings::default(),
        health_settings: dynamic_rate_limit_health::Settings::default(),
        usage_cache: cache,
        tasks: Arc::new(TaskTracker::new()),
        ports: hook_ports(),
    }
}

fn limiter_with_ports<Files, Access>(
    inputs: V3LimiterInputs,
    ports: BatchPorts<Files, Access>,
) -> V3Limiter
where
    Files: BatchFileSource + 'static,
    Access: BatchModelAccess<Error = Infallible> + 'static,
{
    let (hook, batch_shared) = build_limiter(inputs);
    let batch_store = install_batch_with_ports(&hook, batch_shared, ports);
    V3Limiter { hook, batch_store }
}

struct Rig {
    limiter: V3Limiter,
    cache: Arc<DualCache<LocalMemoryOps>>,
    fetches: Arc<AtomicUsize>,
}

fn rig(content: &str) -> Rig {
    rig_fetch(BatchFileFetch::Content(content.as_bytes().to_vec()))
}

fn rig_fetch(response: BatchFileFetch) -> Rig {
    let cache = dual();
    let fetches = Arc::new(AtomicUsize::new(0));
    let files = FakeFiles {
        response,
        fetches: Arc::clone(&fetches),
    };
    let limiter = limiter_with_ports(
        limiter_inputs(Arc::clone(&cache)),
        BatchPorts {
            files,
            access: AllowAccess,
            counter: None,
        },
    );
    Rig {
        limiter,
        cache,
        fetches,
    }
}

fn auth(json: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_str(json).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

fn batch_data() -> RequestData {
    let mut data = RequestData::new();
    data.insert("input_file_id".to_owned(), Json::Text("file-1".to_owned()));
    data
}

fn provider_request<'params>(
    file_id: &'params str,
    params: &'params JsonObject,
) -> BatchFileRequest<'params> {
    BatchFileRequest::Provider {
        file_id,
        params,
        caller: None,
    }
}

fn provider_params(provider: &str) -> JsonObject {
    JsonObject::from([
        (
            "custom_llm_provider".to_owned(),
            Json::Text(provider.to_owned()),
        ),
        ("api_key".to_owned(), Json::Bool(true)),
    ])
}

async fn save_and_pop_reservation(
    limiter: &V3Limiter,
    cache: &Arc<DualCache<LocalMemoryOps>>,
    stash: &RequestStashSlot,
) {
    let created = stash.get_or_create();
    let reservation = created
        .state
        .lock()
        .unwrap()
        .batch_enqueued_reservation
        .clone()
        .unwrap();
    limiter
        .batch_store
        .save_reservation("batch-1", &reservation)
        .await
        .unwrap();
    let stored = cache.get_cache("batch_enqueued_token_reservation:batch-1", true);
    assert!(matches!(stored, Some(Json::Text(_))));
    let popped = limiter
        .batch_store
        .pop_reservation("batch-1")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(popped.tokens, reservation.tokens);
    assert_eq!(
        cache.get_cache("batch_enqueued_token_reservation:batch-1", true),
        None
    );
}

fn hook_request<'request>(
    auth: &'request UserAPIKeyAuth,
    data: &'request mut RequestData,
    stash: &'request RequestStashSlot,
) -> PreCallHookRequest<'request> {
    PreCallHookRequest {
        auth,
        data,
        call_type: HookCallType::Known(CallType::AcreateBatch),
        endpoint: CapEndpoint::Generic,
        stash,
    }
}

fn number(value: i64) -> Json {
    Json::Number(Number::from(value))
}

fn assert_counter(cache: &Arc<DualCache<LocalMemoryOps>>, key: &str, value: i64) {
    assert_eq!(cache.get_cache(key, true), Some(number(value)));
}

fn assert_batch_rejection(result: Result<(), PreCallHookError>) -> ProxyRateLimitError {
    let failed = result.unwrap_err();
    let PreCallHookError::RateLimited(error) = failed else {
        panic!("expected rate limited, got {failed:?}");
    };
    assert_eq!(error.category, RateLimitCategory::LitellmBatchRateLimit);
    assert_eq!(error.rate_limit_type, Some(RateLimitDimension::Tokens));
    *error
}

#[tokio::test]
async fn batch_limiter_admits_batch_under_key_tpm_limit() {
    let rig = rig(FILE);
    let auth = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    rig.limiter
        .hook
        .pre_call_hook(hook_request(&auth, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(rig.fetches.load(Ordering::SeqCst), 1_usize);
    assert_counter(&rig.cache, "{api_key:key-1}:tokens", 10_i64);
    assert_eq!(data.get("_batch_token_count"), None);
    assert_eq!(data.get("_batch_request_count"), None);
}

#[tokio::test]
async fn batch_limiter_rejects_batch_over_key_tpm_limit() {
    let rig = rig(FILE);
    let auth = auth(r#"{"api_key":"key-1","tpm_limit":5}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    let result = rig
        .limiter
        .hook
        .pre_call_hook(hook_request(&auth, &mut data, &stash))
        .await;
    let error = assert_batch_rejection(result);
    assert!(error.message.contains("batch tokens rate limit reached"));
    assert_eq!(rig.cache.get_cache("{api_key:key-1}:tokens", true), None);
}

#[tokio::test]
async fn batch_limiter_reserves_batch_tokens_in_token_store() {
    let rig = rig(FILE);
    let auth = auth(r#"{"api_key":"key-1","metadata":{"batch_enqueued_token_limit":20}}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    rig.limiter
        .hook
        .pre_call_hook(hook_request(&auth, &mut data, &stash))
        .await
        .unwrap();
    assert_counter(&rig.cache, "batch_enqueued_tokens:api_key:key-1", 10_i64);
    let created = stash.get_or_create();
    let reservation = created
        .state
        .lock()
        .unwrap()
        .batch_enqueued_reservation
        .clone()
        .unwrap();
    assert_eq!(reservation.tokens, 10_i64);
    assert_eq!(
        reservation.scopes,
        vec![BatchEnqueuedTokenScope {
            key: ScopeKey::ApiKey,
            value: "key-1".to_owned(),
            limit: 20_i64,
        }]
    );
}

#[tokio::test]
async fn batch_limiter_rejects_enqueued_reservation_over_limit() {
    let rig = rig(FILE);
    let auth = auth(r#"{"api_key":"key-1","metadata":{"batch_enqueued_token_limit":5}}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    let result = rig
        .limiter
        .hook
        .pre_call_hook(hook_request(&auth, &mut data, &stash))
        .await;
    let error = assert_batch_rejection(result);
    assert!(
        error
            .message
            .contains("batch enqueued token limit reached for api_key: key-1")
    );
    assert_eq!(
        rig.cache
            .get_cache("batch_enqueued_tokens:api_key:key-1", true),
        None
    );
    let created = stash.get_or_create();
    assert_eq!(
        created.state.lock().unwrap().batch_enqueued_reservation,
        None
    );
}

#[tokio::test]
async fn batch_limiter_skips_file_without_configured_limits() {
    let rig = rig(FILE);
    let auth = auth(r#"{"api_key":"key-1"}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    rig.limiter
        .hook
        .pre_call_hook(hook_request(&auth, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(rig.fetches.load(Ordering::SeqCst), 0_usize);
    assert_eq!(
        rig.cache
            .get_cache("batch_enqueued_tokens:api_key:key-1", true),
        None
    );
    let created = stash.get_or_create();
    assert_eq!(
        created.state.lock().unwrap().batch_enqueued_reservation,
        None
    );
}

#[tokio::test]
async fn batch_limiter_malformed_file_id_answers_unverifiable() {
    let rig = rig(FILE);
    let auth = auth(r#"{"api_key":"key-1","tpm_limit":20}"#);
    let stash = RequestStashSlot::default();
    let mut data = RequestData::new();
    data.insert("input_file_id".to_owned(), number(1_i64));
    let result = rig
        .limiter
        .hook
        .pre_call_hook(hook_request(&auth, &mut data, &stash))
        .await;
    let failed = result.unwrap_err();
    let PreCallHookError::Admission(WindowedAdmissionError::Unverifiable(error)) = failed else {
        panic!("expected unverifiable, got {failed:?}");
    };
    assert_eq!(error.status_code, 400_u16);
    assert_eq!(
        error.detail.get("error").map(String::as_str),
        Some("the batch request field input_file_id has the wrong type")
    );
}

#[tokio::test]
async fn batch_limiter_v3_limiter_installs_batch_limiter() {
    let cache = dual();
    let fetches = Arc::new(AtomicUsize::new(0));
    let files = FakeFiles {
        response: BatchFileFetch::Content(FILE.as_bytes().to_vec()),
        fetches: Arc::clone(&fetches),
    };
    let limiter = limiter_with_ports(
        limiter_inputs(Arc::clone(&cache)),
        BatchPorts {
            files,
            access: AllowAccess,
            counter: Some(Arc::new(FixedCounter(7_usize))),
        },
    );
    let fields = auth(r#"{"api_key":"key-1","metadata":{"batch_enqueued_token_limit":20}}"#);
    let stash = RequestStashSlot::default();
    let mut data = batch_data();
    limiter
        .hook
        .pre_call_hook(hook_request(&fields, &mut data, &stash))
        .await
        .unwrap();
    assert_eq!(fetches.load(Ordering::SeqCst), 1_usize);
    assert_counter(&cache, "batch_enqueued_tokens:api_key:key-1", 7_i64);
    let created = stash.get_or_create();
    let reservation = created
        .state
        .lock()
        .unwrap()
        .batch_enqueued_reservation
        .clone()
        .unwrap();
    assert_eq!(reservation.tokens, 7_i64);
    save_and_pop_reservation(&limiter, &cache, &stash).await;
}

#[test]
fn batch_limiter_default_v3_limiter_installs_batch_limiter() {
    let limiter = v3_limiter(limiter_inputs(dual()));
    limiter.hook.assembly.batch_limiter().unwrap();
}

#[test]
fn batch_limiter_optional_file_text_handles_missing_null_empty_and_text() {
    let params = JsonObject::from([
        ("null".to_owned(), Json::Null),
        ("empty".to_owned(), Json::Text(String::new())),
        ("text".to_owned(), Json::Text("value".to_owned())),
        ("api_key".to_owned(), Json::Bool(true)),
    ]);
    assert_eq!(optional_text(&params, "missing").unwrap(), None);
    assert_eq!(optional_text(&params, "null").unwrap(), None);
    assert_eq!(optional_text(&params, "empty").unwrap(), None);
    assert_eq!(
        optional_text(&params, "text").unwrap(),
        Some("value".to_owned())
    );
    let settings = ResourceSdkSettings::from(ConfiguredSettings::default());
    let environment = BTreeMap::new();
    assert!(matches!(
        client_args(&params, &settings, &environment),
        Err(FileSourceError::InvalidParameter { .. })
    ));
    let args = client_args(
        &JsonObject::from([
            ("api_key".to_owned(), Json::Text("secret".to_owned())),
            (
                "api_base".to_owned(),
                Json::Text("https://api.example".to_owned()),
            ),
            ("organization".to_owned(), Json::Text("org".to_owned())),
        ]),
        &settings,
        &environment,
    )
    .unwrap();
    assert_eq!(args.api_base.as_deref(), Some("https://api.example"));
    assert_eq!(args.organization.as_deref(), Some("org"));
}

#[tokio::test]
async fn batch_limiter_file_source_answers_managed_and_unsupported_provider_requests() {
    let source = ProviderFileSource::default();
    let auth = auth(r#"{"api_key":"key"}"#);
    assert_eq!(
        source
            .fetch(BatchFileRequest::Managed {
                file_id: "f",
                caller: &auth
            })
            .await
            .unwrap(),
        BatchFileFetch::ManagedUnavailable(BatchManagedFileError::HookMissing)
    );
    let params = provider_params("azure");
    let unsupported = source.fetch(provider_request("f", &params)).await.unwrap();
    assert!(matches!(
        unsupported,
        BatchFileFetch::Http(error)
            if error.status == 400 && error.detail == Json::Text("unsupported `azure`".to_owned())
    ));
    let openai_params = provider_params("openai");
    let invalid = source
        .fetch(provider_request("f", &openai_params))
        .await
        .unwrap_err();
    assert!(matches!(
        invalid,
        FileSourceError::InvalidParameter { field: "api_key" }
    ));
}

#[tokio::test]
async fn batch_limiter_model_access_reports_fallback_decisions() {
    let access = KeyModelAccess;
    let caller = auth(r#"{"api_key":"key"}"#);
    assert!(!access.database_available());
    assert!(matches!(
        access.team("team").await.unwrap(),
        BatchTeamLookup::Failed
    ));
    assert!(matches!(
        access
            .key_group_grants("model", &caller, &())
            .await
            .unwrap(),
        BatchKeyGrant::Denied
    ));
    assert!(matches!(
        access
            .member_can_access("model", &caller, &())
            .await
            .unwrap(),
        BatchAccessCheck::Allowed
    ));
    assert!(matches!(
        access.team_can_access("model", &caller, &()).await.unwrap(),
        BatchAccessCheck::Failed { .. }
    ));
    assert!(matches!(
        access.key_can_call("model", &caller).await.unwrap(),
        BatchAccessCheck::Allowed
    ));
    let restricted = auth(r#"{"api_key":"scoped","models":["gpt-4o"]}"#);
    assert!(matches!(
        access.key_can_call("gpt-4o", &restricted).await.unwrap(),
        BatchAccessCheck::Allowed
    ));
    assert!(matches!(
        access.key_can_call("claude-3", &restricted).await.unwrap(),
        BatchAccessCheck::Denied { .. }
    ));
}
