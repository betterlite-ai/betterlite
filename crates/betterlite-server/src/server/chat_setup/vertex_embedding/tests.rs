#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use axum::http::{HeaderMap, StatusCode};
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::sections::vertex_credential_sources::vertex_settings::AdcEnvironment;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_core::operation::embedding::{
    EmbeddingCall, EmbeddingCallInput, EmbeddingFailure, EmbeddingResult,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::embedding::{EmbeddingError, EmbeddingRequest};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_tokenizer::count::runtime::runtime_counter;
use betterlite_vertex::credential_sources::aws::AwsCredentialsSource;
use betterlite_vertex::credential_sources::error::CredentialSourceError;
use betterlite_vertex::credential_sources::files::StdFiles;
use betterlite_vertex::credential_sources::handles::LoadDeps;
use betterlite_vertex::credential_sources::sdk::{
    CredentialClock, GoogleAuth, HttpPolicy, TokenSource,
};
use betterlite_vertex::gemini_embedding_records::usage::TextTokenCounter as _;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use sha2::{Digest as _, Sha256};
use tokio_util::task::TaskTracker;

use super::counter::RuntimeTextCounter;
use super::executor::VertexCredentialExecutor;
use super::vertex_credential_cache;
use super::{VertexEmbeddingSetupError, vertex_embedding_calls};
use crate::routes::tests::state_for;
use crate::server::chat_setup::chat_executor;
use crate::server::chat_setup::provider_call::embedding::tests::{AZURE_ANSWER, post_to};
use crate::server::shared_state::shared;
use crate::state::ServerState;

const EPOCH_SECONDS: u64 = 1_000;
// the fixed clock plus the executor's assumed 600 second token lifetime
const REFRESHED_EXPIRY_SECONDS: u64 = 1_600;

pub(crate) fn test_vertex_mint() -> CredentialCache {
    struct MissingCredentials;
    impl CredentialExecutor for MissingCredentials {
        fn load<'borrow>(
            &'borrow self,
            _credentials: Option<&'borrow ConfiguredCredentials>,
            _project: Option<&'borrow str>,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<LoadedCredential, CredentialCacheError>>
                    + Send
                    + 'borrow,
            >,
        > {
            Box::pin(ready(Err(CredentialCacheError::MissingCredentials)))
        }

        fn refresh<'borrow>(
            &'borrow self,
            _credential: &'borrow CredentialSnapshot,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>>
                    + Send
                    + 'borrow,
            >,
        > {
            Box::pin(ready(Err(CredentialCacheError::MissingToken)))
        }
    }

    CredentialCache::new(Arc::new(FixedClock), Arc::new(MissingCredentials))
}

struct FixedClock;

impl CredentialClock for FixedClock {
    fn now(&self) -> SystemTime {
        SystemTime::UNIX_EPOCH
            .checked_add(Duration::from_secs(EPOCH_SECONDS))
            .unwrap()
    }
}

struct FixedSource(&'static str);

impl TokenSource for FixedSource {
    fn access_token(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<SecretString, CredentialSourceError>> + Send + '_>>
    {
        Box::pin(async move { Ok(SecretString::from(self.0.to_owned())) })
    }
}

fn digest(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn chain(environment: &[(&str, &str)]) -> AwsCredentialChain {
    let map: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let secrets = SecretLookup::environment_only();
    AwsCredentialChain::from_environment(map, &client(), Arc::new(secrets)).unwrap()
}

fn executor_with(
    aws: Arc<dyn AwsCredentialsSource>,
    handles: BTreeMap<String, Arc<dyn TokenSource>>,
) -> VertexCredentialExecutor {
    VertexCredentialExecutor {
        environment: AdcEnvironment::default(),
        google: GoogleAuth {
            client: client(),
            policy: HttpPolicy::default(),
        },
        clock: Arc::new(FixedClock),
        handles: Mutex::new(handles),
        aws,
    }
}

fn build_executor(handles: BTreeMap<String, Arc<dyn TokenSource>>) -> VertexCredentialExecutor {
    executor_with(Arc::new(chain(&[])), handles)
}

fn region_settings() -> AwsSettings {
    AwsSettings {
        access_key_id: None,
        secret_access_key: None,
        session_token: None,
        region_name: Some("us-east-1".to_owned()),
        session_name: None,
        profile_name: None,
        role_name: None,
        web_identity_token: None,
        sts_endpoint: None,
        external_id: None,
        session_tags: None,
        role_arn: None,
        web_identity_token_file: None,
        bearer_token: None,
    }
}

fn snapshot(token: Option<&str>, project: Option<&str>) -> CredentialSnapshot {
    CredentialSnapshot {
        token: token.map(|text| SecretString::from(text.to_owned())),
        state: None,
        expires_at: None,
        expired: None,
        valid: None,
        quota_project_id: None,
        project_id: project.map(str::to_owned),
    }
}

fn load_config(model_list: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(model_list)
    .unwrap()
}

const OPENAI_ONLY: &str = "model_list:\n  - model_name: chat\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: key\n";
const VERTEX: &str = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: vertex_ai/text-embedding-004\n      vertex_project: pinned-project\n";

#[test]
fn a_config_without_a_vertex_deployment_builds_no_call() {
    let config = load_config(OPENAI_ONLY);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let calls = vertex_embedding_calls(&config, &chat, &TaskTracker::new(), &chain(&[])).unwrap();
    assert!(calls.is_none());
}

#[tokio::test]
async fn vertex_embedding_mesh_follows_a_swapped_cost_map() {
    // The text API reaches authentication. embedContent rejects tokens before authentication.
    let config = load_config(&format!("{VERTEX}      vertex_credentials: garbage\n"));
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let tasks = TaskTracker::new();
    let calls = vertex_embedding_calls(&config, &chat, &tasks, &chain(&[]))
        .unwrap()
        .unwrap();
    let request = EmbeddingRequest::parse(br#"{"model":"embed","input":[1,2]}"#).unwrap();
    let deployment = chat.deployments.first().unwrap();
    let input = || EmbeddingCallInput {
        deployment: deployment.clone(),
        request: &request,
    };
    let Err(EmbeddingFailure::Internal { message }) = calls.embed(input()).await else {
        panic!("text embeddings should attempt to load the pinned credentials");
    };
    assert!(message.contains("Vertex embedding credentials"));
    let catalog = ModelCatalog::parse(
        br#"{"vertex_ai/text-embedding-004":{"mode":"embedding","litellm_provider":"vertex_ai","uses_embed_content":true}}"#,
        UnknownFields::Reject,
    )
    .unwrap();
    chat.model_cost
        .store(Arc::new(CatalogSnapshot::from(Arc::new(catalog))));
    let Err(EmbeddingFailure::Route(EmbeddingError::Unsupported { name })) =
        calls.embed(input()).await
    else {
        panic!("embedContent should reject token input");
    };
    assert_eq!(name, "input");
}

#[test]
fn a_vertex_deployment_builds_the_call() {
    let config = load_config(VERTEX);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let calls = vertex_embedding_calls(&config, &chat, &TaskTracker::new(), &chain(&[])).unwrap();
    assert!(calls.is_some());
}

const TWO_PROJECTS: &str = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: vertex_ai/text-embedding-004\n      vertex_project: project-a\n      vertex_location: europe-west4\n  - model_name: embed\n    litellm_params:\n      model: vertex_ai/text-embedding-004\n      vertex_project: project-b\n      vertex_location: us-central1\n";
const TWO_IDS: &str = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: vertex_ai/text-embedding-004\n      vertex_project: project-a\n    model_info:\n      id: first\n  - model_name: embed\n    litellm_params:\n      model: vertex_ai/text-embedding-004\n      vertex_project: project-b\n    model_info:\n      id: second\n";

fn pinned_projects(yaml: &str) -> Vec<(String, Option<String>, Option<String>)> {
    let config = load_config(yaml);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    chat.deployments
        .iter()
        .map(|deployment| {
            (
                deployment.model_id.clone(),
                deployment.vertex_project.clone(),
                deployment.vertex_location.clone(),
            )
        })
        .collect()
}

#[test]
fn two_vertex_rows_without_ids_each_keep_their_own_pins() {
    let rows = pinned_projects(TWO_PROJECTS);
    let [
        (first_id, first_project, first_location),
        (second_id, second_project, second_location),
    ] = rows.as_slice()
    else {
        panic!("both deployments start");
    };
    // LiteLLM's generate_model_id hashes each row's litellm_params, so the pins never meet under one id
    assert_ne!(first_id, second_id);
    assert_eq!(first_project.as_deref(), Some("project-a"));
    assert_eq!(first_location.as_deref(), Some("europe-west4"));
    assert_eq!(second_project.as_deref(), Some("project-b"));
    assert_eq!(second_location.as_deref(), Some("us-central1"));
}

#[test]
fn two_vertex_rows_without_ids_fill_two_pin_entries() {
    let config = load_config(TWO_PROJECTS);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let embedding = &config.sections.vertex_embedding_dispatch;
    let pinned = super::pinned_deployments(&chat.deployments, embedding).unwrap();
    assert_eq!(pinned.len(), 2);
    let ids: BTreeSet<&String> = chat
        .deployments
        .iter()
        .map(|deployment| &deployment.model_id)
        .collect();
    assert_eq!(pinned.keys().collect::<BTreeSet<_>>(), ids);
}

#[test]
fn an_explicit_id_still_selects_its_original_pins() {
    let rows = pinned_projects(TWO_IDS);
    assert_eq!(
        rows,
        [
            ("first".to_owned(), Some("project-a".to_owned()), None),
            ("second".to_owned(), Some("project-b".to_owned()), None),
        ]
    );
}

#[tokio::test]
async fn vertex_credential_cache_uses_the_server_executor() {
    let config = load_config(VERTEX);
    let executor = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(3)).unwrap();
    let shared = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .unwrap();
    let state = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let cache = vertex_credential_cache(&state);
    let invalid = ConfiguredCredentials::from_text("garbage".to_owned()).unwrap();

    assert!(matches!(
        cache
            .get_access_token(Some(&invalid), Some("pinned-project"))
            .await,
        Err(CredentialCacheError::Load(_))
    ));
}

#[test]
fn a_pin_that_is_not_text_or_an_object_names_the_deployment() {
    let yaml = "model_list:\n  - model_name: embed\n    litellm_params:\n      model: vertex_ai/text-embedding-004\n      vertex_credentials: 5\n";
    let config = load_config(yaml);
    let chat = chat_executor(&config, &BTreeMap::new(), StdRng::seed_from_u64(1)).unwrap();
    let Err(VertexEmbeddingSetupError::Pinned { model_name, .. }) =
        vertex_embedding_calls(&config, &chat, &TaskTracker::new(), &chain(&[]))
    else {
        panic!("a numeric credential pin must stop startup");
    };
    assert_eq!(model_name, "embed");
}

#[tokio::test]
async fn an_aws_federated_credential_resolves_through_the_chain() {
    let executor = executor_with(
        Arc::new(chain(&[
            ("AWS_ACCESS_KEY_ID", "AKIA-CHAIN"),
            ("AWS_SECRET_ACCESS_KEY", "secret-chain"),
        ])),
        BTreeMap::new(),
    );
    let deps = LoadDeps {
        environment: &executor.environment,
        files: &StdFiles,
        http: &executor.google,
        aws: Arc::clone(&executor.aws),
        clock: Arc::clone(&executor.clock),
    };
    let credentials = deps
        .aws
        .credentials(&region_settings())
        .await
        .expect("the chain resolves the environment keys");
    assert_eq!(credentials.access_key_id.expose_secret(), "AKIA-CHAIN");
    assert_eq!(
        credentials.secret_access_key.expose_secret(),
        "secret-chain"
    );
}

#[tokio::test]
async fn refresh_moves_the_handle_to_the_new_token() {
    let source: Arc<dyn TokenSource> = Arc::new(FixedSource("new-token"));
    let executor = build_executor(BTreeMap::from([(digest("old-token"), source)]));
    let stale = snapshot(Some("old-token"), Some("project"));
    let refreshed = executor.refresh(&stale).await.unwrap();
    assert_eq!(refreshed.token.unwrap().expose_secret(), "new-token");
    assert_eq!(refreshed.project_id.as_deref(), Some("project"));
    assert_eq!(
        refreshed.expires_at,
        SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(REFRESHED_EXPIRY_SECONDS))
    );
    let handles = executor.handles.lock().unwrap();
    assert!(handles.contains_key(&digest("new-token")));
    assert!(!handles.contains_key(&digest("old-token")));
    // the map holds digests, so no key is a plain token
    assert!(!handles.contains_key("new-token"));
    assert!(handles.keys().all(|key| key.len() == 64));
    drop(handles);
}

#[tokio::test]
async fn refresh_of_an_untracked_token_fails() {
    let executor = build_executor(BTreeMap::new());
    let result = executor
        .refresh(&snapshot(Some("unknown"), Some("project")))
        .await;
    assert!(matches!(
        result,
        Err(CredentialCacheError::MissingCredentials)
    ));
}

#[tokio::test]
async fn refresh_without_a_token_fails() {
    let executor = build_executor(BTreeMap::new());
    let result = executor.refresh(&snapshot(None, Some("project"))).await;
    assert!(matches!(result, Err(CredentialCacheError::MissingToken)));
}

#[tokio::test]
async fn load_reports_an_unreadable_credential() {
    let executor = build_executor(BTreeMap::new());
    let credentials = ConfiguredCredentials::from_text("garbage".to_owned()).unwrap();
    let result = executor.load(Some(&credentials), Some("project")).await;
    assert!(matches!(result, Err(CredentialCacheError::Load(_))));
    assert!(executor.handles.lock().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn the_text_counter_counts_with_the_bundled_vocabulary() {
    let config = load_config(VERTEX);
    let model_cost = Arc::new(CatalogStore::bundled());
    let counter = RuntimeTextCounter {
        counter: runtime_counter(&config, &Arc::new(client()), &model_cost).unwrap(),
    };
    assert_eq!(
        counter
            .count_text("gemini-embedding-001", "hello world")
            .unwrap(),
        2
    );
}

struct InspectVertex;

#[async_trait]
impl EmbeddingCall for InspectVertex {
    async fn embed(
        &self,
        call: EmbeddingCallInput<'_>,
    ) -> Result<EmbeddingResult, EmbeddingFailure> {
        assert_eq!(call.request.user, None);
        assert_eq!(
            call.request.passthrough["extra_headers"]["x-trace"],
            "extra"
        );
        assert_eq!(call.request.dimensions, None);
        assert!(!call.request.passthrough.contains_key("drop_params"));
        Ok(EmbeddingResult {
            response: serde_json::from_str(AZURE_ANSWER).unwrap(),
            upstream_headers: HeaderMap::new(),
            upstream_time: Duration::ZERO,
        })
    }
}

#[rstest]
#[case::reject(false, StatusCode::BAD_REQUEST)]
#[case::drop(true, StatusCode::OK)]
#[tokio::test]
async fn installed_vertex_receives_the_checked_parameters(
    #[case] drop_user: bool,
    #[case] expected: StatusCode,
) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(
        "model_list:\n- model_name: emb\n  litellm_params: {model: vertex_ai/gemini-embedding-2, headers: {x-trace: base}}\n",
    )
    .unwrap();
    let body = format!(
        r#"{{"model":"emb","input":"hello","user":"u","dimensions":8,"extra_headers":{{"x-trace":"extra"}},"drop_params":{drop_user},"additional_drop_params":["dimensions"]}}"#
    );
    let response = post_to(state_for(&config), Some(Arc::new(InspectVertex)), &body).await;
    assert_eq!(response.status(), expected);
}
