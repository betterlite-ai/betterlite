use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::iter::once;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::routing::get;
use betterlite_config::loader::{ConfigLoader, parse_view};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::file_credentials::hints::ModelHints;
use betterlite_core::api::file_credentials::routing::{RoutingRequest, handle_model_based_routing};
use betterlite_core::api::model_credentials::{
    CredentialSource as _, prepare_data_with_credentials, trusted_snapshot,
};
use betterlite_core::api::vertex_service_bindings::SLOT;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve as answer_once};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router_ports::proxy_router::{parts::RouterParts, router::ProxyRouter};
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use std::time::Duration;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::super::production::catalog::{ConfigCatalog, ConfigGrants};
use super::super::production::{server_sdk, state};
use super::super::{V1_FILE_PATH, serve};
use super::support::{Sdk, caller};
use crate::api::file_content_route::catalog::file_pins;
use crate::routes::tests::executor_and_shared;
use crate::server::chat_setup::vertex_embedding::credential_parts;
use crate::state::ServerState;

// the inactive Vertex row sits at startup index 1, which the active row's numeric id also names
const CONFIG: &str = "
general_settings: {master_key: sk-live}
credential_list:
  - credential_name: old
    credential_info: {}
    credential_values: {vertex_credentials: old.json, vertex_project: old-project, gcs_bucket_name: old-bucket}
  - credential_name: new
    credential_info: {}
    credential_values: {vertex_credentials: new.json, vertex_project: new-project, gcs_bucket_name: new-bucket}
  - credential_name: broken
    credential_info: {}
    credential_values: {vertex_credentials: broken.json, gcs_bucket_name: new-bucket, extra_headers: 'Bearer x'}
model_list:
  - model_name: north
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-dev}
    model_info: {id: dev-openai, supported_environments: [development]}
  - model_name: north
    litellm_params: {model: vertex_ai/gemini-2.5-flash, vertex_credentials: dev.json, vertex_project: dev-project, gcs_bucket_name: new-bucket}
    model_info: {id: dev, supported_environments: [development]}
  - model_name: north
    litellm_params: {model: vertex_ai/gemini-2.5-flash, litellm_credential_name: old, vertex_credentials: inline.json, vertex_project: inline-project, vertex_location: us-central1, gcs_bucket_name: inline-bucket}
    model_info: {id: '1'}
  - model_name: south
    litellm_params: {model: openai/gpt-4o, api_base: 'http://127.0.0.1:1/v1', api_key: sk-south}
";

#[derive(Deserialize)]
struct Deployments {
    model_list: Vec<ModelEntry>,
}

type Asked = Arc<Mutex<Vec<(Option<String>, Option<String>)>>>;

// records the account and project a metadata call signs with, then fails so no request leaves the host
struct Recording {
    asked: Asked,
}

impl CredentialExecutor for Recording {
    fn load<'borrow>(
        &'borrow self,
        credentials: Option<&'borrow ConfiguredCredentials>,
        project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        let account = credentials.and_then(ConfiguredCredentials::as_text);
        self.asked
            .lock()
            .unwrap()
            .push((account.map(str::to_owned), project.map(str::to_owned)));
        Box::pin(ready(Err(CredentialCacheError::MissingCredentials)))
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow CredentialSnapshot,
    ) -> Pin<
        Box<dyn Future<Output = Result<CredentialSnapshot, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(ready(Err(CredentialCacheError::MissingToken)))
    }
}

const NEW_FILE: &str = "gs://new-bucket/litellm-vertex-files/f?model=north";

// points the live active row at another named credential, after the routes were built
fn point(router: &ProxyRouter, credential: &str) {
    let mut catalog = router.catalog_snapshot();
    let index = catalog.id_index["1"];
    let row = &mut Arc::make_mut(&mut catalog).models[index];
    let name = Json::Text(credential.to_owned());
    row.litellm_params
        .insert("litellm_credential_name".to_owned(), name);
    *router.catalog.write().unwrap() = catalog;
}

async fn metadata(routes: &Router, path: &str) -> (StatusCode, String) {
    let request = Request::get(format!("/v1/files/{path}"))
        .extension(caller())
        .body(Body::empty())
        .unwrap();
    let response = routes.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

struct Mounted {
    server: ServerState,
    routes: Router,
    asked: Asked,
}

// the metadata route over a recording executor, mounted before any router is installed
fn mount(source: &str) -> Mounted {
    let env = BTreeMap::from([("LITELLM_ENVIRONMENT".to_owned(), "production".to_owned())]);
    let config = ConfigLoader {
        lookup: env.clone(),
    }
    .load(source)
    .unwrap();
    let (executor, shared) = executor_and_shared(&config, env, None);
    let server = ServerState::new(&config, Arc::new(executor), Arc::new(shared));
    let live = &server.shared;
    let asked = Asked::default();
    let (clock, _) = credential_parts(&config, &live.client, &live.aws_credentials);
    let mut sdk = server_sdk(&config, live);
    let recording = Arc::new(Recording {
        asked: Arc::clone(&asked),
    });
    sdk.reads.dispatch.vertex = CredentialCache::new(clock, recording);
    let mut read = state(&config, live, Arc::clone(&server.redactor));
    read.sdk = Arc::new(sdk);
    let routes = Router::new()
        .route(V1_FILE_PATH, get(serve::<ConfigCatalog, ConfigGrants>))
        .with_state(Arc::new(read));
    Mounted {
        server,
        routes,
        asked,
    }
}

// the router a config's model list builds, installed on the running server
async fn install(server: &ServerState, source: &str) -> Arc<ProxyRouter> {
    let live = &server.shared;
    let construction = RouterConstruction::read(&live.live_secrets.lookup, &live.environment).await;
    let mut parts = RouterParts::from_config(&server.config, false, construction);
    parts.entries = parse_view::<Deployments>(source).unwrap().0.model_list;
    assert!(live.router.install(ProxyRouter::build(parts).unwrap()));
    live.router.get().unwrap()
}

#[tokio::test]
async fn live_file_metadata() {
    let Mounted {
        server,
        routes,
        asked,
    } = mount(CONFIG);
    let router = install(&server, CONFIG).await;
    point(&router, "new");
    let (_, mismatch) = metadata(
        &routes,
        "gs://inline-bucket/litellm-vertex-files/f?model=north",
    )
    .await;
    assert!(
        mismatch.contains("file_id bucket does not match the configured storage bucket"),
        "{mismatch}"
    );
    assert!(asked.lock().unwrap().is_empty());
    let (_, minted) = metadata(&routes, NEW_FILE).await;
    let signed = vec![(Some("new.json".to_owned()), Some("new-project".to_owned()))];
    assert_eq!(*asked.lock().unwrap(), signed, "{minted}");
    point(&router, "broken");
    let (status, rejected) = metadata(&routes, NEW_FILE).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{rejected}");
    assert!(rejected.contains("extra_headers"), "{rejected}");
    assert!(!rejected.contains("Bearer x"), "{rejected}");
    // a non-Vertex row the live router selects keeps its startup transport credentials
    let (openai, reached) = metadata(&routes, "file-abc?model=south").await;
    assert_ne!(openai, StatusCode::BAD_REQUEST, "{reached}");
    // a deployment gone from the live router never falls back to its startup row
    *router.catalog.write().unwrap() = Arc::new(DeploymentCatalog::default());
    let (missing, unknown) = metadata(&routes, NEW_FILE).await;
    assert_eq!(missing, StatusCode::BAD_REQUEST, "{unknown}");
    assert_eq!(*asked.lock().unwrap(), signed);
}

#[tokio::test]
async fn live_file_private_fields() {
    let source = CONFIG
        .replace("new-project,", "new-project, api_key: new-key,")
        .replace(
            "inline-bucket}",
            "inline-bucket, bucket_name: alias-bucket}",
        );
    let Mounted { server, .. } = mount(&source);
    let read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    let router = install(&server, &source).await;
    point(&router, "new");
    let files = read.catalog.unwrap().for_metadata().unwrap();
    let credentials = files
        .credentials_with_provider("north", None)
        .unwrap()
        .unwrap();
    let mut data = JsonObject::new();
    let public = prepare_data_with_credentials(&mut data, &credentials, None, true).unwrap();
    assert!(!data.contains_key(SLOT));
    assert!(!data.contains_key("_vertex_file_fields"));
    assert!(!data.contains_key("vertex_credentials"));
    assert!(!data.contains_key("vertex_project"));
    assert!(!data.contains_key("gcs_bucket_name"));
    assert!(!data.contains_key("bucket_name"));
    assert!(!data.contains_key("api_key"));
    assert_eq!(public.values[SLOT].expose_secret(), "1");
    let pins = files.metadata_pins().unwrap().unwrap();
    assert!(!pins.values.contains_key(SLOT));
    assert!(!pins.values.contains_key("_vertex_file_fields"));
    assert_eq!(
        pins.values["vertex_credentials"].expose_secret(),
        "new.json"
    );
    assert_eq!(pins.values["vertex_project"].expose_secret(), "new-project");
    assert_eq!(pins.values["gcs_bucket_name"].expose_secret(), "new-bucket");
    assert_eq!(pins.values["bucket_name"].expose_secret(), "alias-bucket");
    assert_eq!(pins.values["api_key"].expose_secret(), "new-key");
}

#[tokio::test]
async fn live_file_late_router() {
    let (startup, _) = CONFIG.split_once("model_list:").unwrap();
    let Mounted {
        server,
        routes,
        asked,
    } = mount(startup);
    let (absent, refused) = metadata(&routes, NEW_FILE).await;
    assert_eq!(absent, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert!(refused.contains("Router not initialized"), "{refused}");
    point(install(&server, CONFIG).await.as_ref(), "new");
    let (_, minted) = metadata(&routes, NEW_FILE).await;
    let signed = vec![(Some("new.json".to_owned()), Some("new-project".to_owned()))];
    assert_eq!(*asked.lock().unwrap(), signed, "{minted}");
}

#[tokio::test]
async fn live_file_twin_id() {
    let Mounted {
        server,
        routes,
        asked,
    } = mount(CONFIG);
    let router = install(&server, CONFIG).await;
    // another group holds the same explicit id before and after it, so neither the id map nor the first id match names its row
    let live = router.catalog_snapshot();
    let mut twin = live.models[live.id_index["1"]].clone();
    "west".clone_into(&mut twin.model_name);
    let name = Json::Text("new".to_owned());
    twin.litellm_params
        .insert("litellm_credential_name".to_owned(), name);
    let mut catalog = DeploymentCatalog::default();
    let rows = once(&twin).chain(&live.models).chain(once(&twin));
    rows.for_each(|row| catalog.push(row.clone()));
    *router.catalog.write().unwrap() = Arc::new(catalog);
    let old = "gs://old-bucket/litellm-vertex-files/f?model=north";
    let (_, minted) = metadata(&routes, old).await;
    let signed = vec![(Some("old.json".to_owned()), Some("old-project".to_owned()))];
    assert_eq!(*asked.lock().unwrap(), signed, "{minted}");
}

#[tokio::test]
async fn live_file_wildcard_twin() {
    let Mounted {
        server,
        routes,
        asked,
    } = mount(CONFIG);
    let router = install(&server, CONFIG).await;
    let initial = router.catalog_snapshot();
    let twin = &initial.models[initial.id_index["1"]];
    let mut pattern = twin.clone();
    "fleet-*".clone_into(&mut pattern.model_name);
    pattern.litellm_params.insert(
        "model".to_owned(),
        Json::Text("vertex_ai/gemini-*".to_owned()),
    );
    let mut catalog = DeploymentCatalog::default();
    catalog.index_patterns(&pattern).unwrap();
    catalog.push(pattern);
    catalog.push(twin.clone());
    *router.catalog.write().unwrap() = Arc::new(catalog);
    // The id map now points at the other group, which uses a different account and bucket.
    point(&router, "new");
    let path = "gs://old-bucket/litellm-vertex-files/f?model=fleet-2.5-flash";
    let (_, minted) = metadata(&routes, path).await;
    let signed = vec![(Some("old.json".to_owned()), Some("old-project".to_owned()))];
    assert_eq!(*asked.lock().unwrap(), signed, "{minted}");
    let mut stale = router.catalog_snapshot();
    // Only the other group with the same id remains in the active model list.
    Arc::make_mut(&mut stale).models.remove(0);
    *router.catalog.write().unwrap() = stale;
    let (status, error) = metadata(&routes, path).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{error}");
    assert!(error.contains("failed to resolve model"), "{error}");
    assert_eq!(*asked.lock().unwrap(), signed);
}

#[tokio::test]
async fn live_file_twin_row() {
    let Mounted {
        server,
        routes,
        asked,
    } = mount(CONFIG);
    let router = install(&server, CONFIG).await;
    // a second row of the same group and id is pushed last, so the explicit id names it and not the first match
    let live = router.catalog_snapshot();
    let mut twin = live.models[live.id_index["1"]].clone();
    let name = Json::Text("new".to_owned());
    twin.litellm_params
        .insert("litellm_credential_name".to_owned(), name);
    let mut catalog = live.as_ref().clone();
    catalog.push(twin);
    *router.catalog.write().unwrap() = Arc::new(catalog);
    let (_, minted) = metadata(&routes, "gs://new-bucket/litellm-vertex-files/f?model=1").await;
    let signed = vec![(Some("new.json".to_owned()), Some("new-project".to_owned()))];
    assert_eq!(*asked.lock().unwrap(), signed, "{minted}");
}

#[tokio::test]
async fn live_file_router_handle() {
    let Mounted { server, routes, .. } = mount(CONFIG);
    // a startup model list with no installed router still answers as a missing router
    let (absent, refused) = metadata(&routes, "file-abc?model=south").await;
    assert_eq!(absent, StatusCode::INTERNAL_SERVER_ERROR, "{refused}");
    assert!(refused.contains("Router not initialized"), "{refused}");
    install(&server, CONFIG).await;
    let (missing, unknown) = metadata(&routes, "file-abc?model=nowhere").await;
    assert_eq!(missing, StatusCode::BAD_REQUEST, "{unknown}");
}

// the fixture's finish blocks on a TCP connect and a thread join, so it runs off the async worker
async fn finish(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

#[tokio::test]
async fn live_file_active_openai() {
    let file = r#"{"id":"file-abc","object":"file","bytes":1,"created_at":1,"filename":"a.jsonl","purpose":"batch"}"#;
    let inactive = answer_once(reply("200 OK", &[], file), Duration::ZERO).unwrap();
    let active = answer_once(reply("200 OK", &[], file), Duration::ZERO).unwrap();
    // an inactive OpenAI row of the same name sits before the active one, so only the selected row's id picks the transport
    let rows = format!(
        "  - {{model_name: east, litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-east-dev}}, model_info: {{supported_environments: [development]}}}}\n  - {{model_name: east, litellm_params: {{model: openai/gpt-4o, api_base: 'http://{}/v1', api_key: sk-east}}}}\n",
        inactive.address, active.address
    );
    let source = format!("{CONFIG}{rows}");
    let Mounted { server, routes, .. } = mount(&source);
    install(&server, &source).await;
    let (_, body) = metadata(&routes, "file-abc?model=east").await;
    let seen = finish(active).await.unwrap();
    assert!(
        seen.line.starts_with("GET /v1/files/file-abc"),
        "{}",
        seen.line
    );
    assert!(seen.head.contains("Bearer sk-east"), "{body}");
    assert!(!seen.head.contains("sk-east-dev"), "{body}");
    assert!(matches!(
        finish(inactive).await,
        Err(FixtureError::NoRequest)
    ));
}

#[tokio::test]
async fn live_file_stale_pin() {
    let Mounted { server, .. } = mount(CONFIG);
    let router = install(&server, CONFIG).await;
    // A caller with only a bare id still needs a live row, even when the startup row survives.
    *router.catalog.write().unwrap() = Arc::new(DeploymentCatalog::default());
    let mut fields = JsonObject::new();
    fields.insert(SLOT.to_owned(), Json::Text("1".to_owned()));
    let mut pins = trusted_snapshot(&fields);
    let error = file_pins(&server.shared, &mut pins).unwrap_err();
    assert!(
        error.message.contains("no longer active"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn live_file_shifted_deployment() {
    let Mounted { server, .. } = mount(CONFIG);
    let router = install(&server, CONFIG).await;
    let live = router.catalog_snapshot();
    let chosen = &live.models[live.id_index["1"]];
    let mut before = chosen.clone();
    before
        .model_info
        .insert("id".to_owned(), Json::Text("before".to_owned()));
    "before".clone_into(&mut before.model_name);
    let mut twin = chosen.clone();
    twin.litellm_params.insert(
        "litellm_credential_name".to_owned(),
        Json::Text("new".to_owned()),
    );
    let mut catalog = DeploymentCatalog::default();
    catalog.push(before);
    catalog.push(chosen.clone());
    catalog.push(twin);
    *router.catalog.write().unwrap() = Arc::new(catalog);
    let read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    let files = read.catalog.unwrap().for_metadata().unwrap();
    let credentials = files
        .credentials_with_provider("north", None)
        .unwrap()
        .unwrap();
    assert_eq!(credentials[SLOT], Json::Text("1".to_owned()));
    // Removing the preceding deployment moves the twin into the selected row's old position.
    let mut changed = router.catalog_snapshot();
    Arc::make_mut(&mut changed).remove("before", 0).unwrap();
    *router.catalog.write().unwrap() = changed;
    let pins = files.metadata_pins().unwrap().unwrap();
    assert_eq!(
        pins.values["vertex_credentials"].expose_secret(),
        "old.json"
    );
    assert_eq!(pins.values["vertex_project"].expose_secret(), "old-project");
    assert_eq!(pins.values["gcs_bucket_name"].expose_secret(), "old-bucket");
}

#[tokio::test]
async fn live_file_openai_groups_share_id() {
    let file = r#"{"id":"file-abc","object":"file","bytes":1,"created_at":1,"filename":"a.jsonl","purpose":"batch"}"#;
    let active = answer_once(reply("200 OK", &[], file), Duration::ZERO).unwrap();
    let rows = format!(
        "  - model_name: east
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{0}/v1', api_key: sk-east}}
    model_info: {{id: shared}}
  - model_name: west
    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{0}/v1', api_key: sk-west}}
    model_info: {{id: shared}}
",
        active.address
    );
    let source = format!("{CONFIG}{rows}");
    let Mounted { server, routes, .. } = mount(&source);
    install(&server, &source).await;
    let read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    let files = read.catalog.unwrap().for_metadata().unwrap();
    let public = files
        .credentials_with_provider("west", None)
        .unwrap()
        .unwrap();
    assert!(!public.contains_key("api_key"));
    let (_, body) = metadata(&routes, "file-abc?model=west").await;
    let seen = finish(active).await.unwrap();
    assert!(seen.head.contains("Bearer sk-west"), "{body}");
    assert!(!seen.head.contains("sk-east"), "{body}");
}

#[tokio::test]
async fn live_file_list_omits_metadata_credentials() {
    let Mounted { server, .. } = mount(CONFIG);
    let read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    install(&server, CONFIG).await;
    let files = read.catalog.unwrap();
    let fields = files
        .credentials_with_provider("north", None)
        .unwrap()
        .unwrap();
    // Team listing copies these fields straight into hook-visible data.
    assert!(!fields.contains_key("_vertex_file_fields"));
    assert!(!fields.contains_key("vertex_credentials"));
    assert!(!fields.contains_key("gcs_bucket_name"));
    assert!(!fields.contains_key("vertex_project"));
}

#[rstest]
#[case::group("model_name", "other")]
#[case::id("id", "replacement")]
#[case::base("api_base", "http://127.0.0.1:2/v1")]
#[case::version("api_version", "2026-01-01")]
#[case::key("api_key", "sk-north")]
#[case::provider("custom_llm_provider", "azure")]
#[tokio::test]
async fn live_file_rejects_replaced_openai_transport(#[case] field: &str, #[case] value: &str) {
    let Mounted { server, .. } = mount(CONFIG);
    let read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    let files = read.catalog.unwrap().for_metadata().unwrap();
    let router = install(&server, CONFIG).await;
    let live = router.catalog_snapshot();
    let mut changed = live.models[live.name_index["south"][0]].clone();
    match field {
        "model_name" => value.clone_into(&mut changed.model_name),
        "id" => {
            changed
                .model_info
                .insert(field.to_owned(), Json::Text(value.to_owned()));
        }
        _ => {
            changed
                .litellm_params
                .insert(field.to_owned(), Json::Text(value.to_owned()));
        }
    }
    let requested = changed.model_name.clone();
    let mut catalog = DeploymentCatalog::default();
    catalog.push(changed);
    *router.catalog.write().unwrap() = Arc::new(catalog);
    let absent = files.credentials_with_provider(&requested, None).unwrap();
    assert!(absent.is_none(), "{field}");
}

#[tokio::test]
async fn live_file_invalid_private_fields() {
    let source = CONFIG.replace(
        "extra_headers: 'Bearer x'",
        "extra_headers: {Authorization: ['Bearer private']}",
    );
    let Mounted { server, routes, .. } = mount(&source);
    point(install(&server, &source).await.as_ref(), "broken");
    let (status, error) = metadata(&routes, NEW_FILE).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(error.contains("extra_headers"));
    assert!(!error.contains("Bearer private"));
}

#[tokio::test]
async fn live_file_routing_debug() {
    let source = CONFIG.replace(
        "new.json",
        "{client_email: private-account, private_key: secret-document}, api_key: named-secret",
    );
    let Mounted { server, .. } = mount(&source);
    let read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    point(install(&server, &source).await.as_ref(), "new");
    let files = read.catalog.unwrap().for_metadata().unwrap();
    let hints = ModelHints {
        body: None,
        query: Some("north".to_owned()),
        header: None,
    };
    let request = RoutingRequest {
        file_id: "file-abc",
        hints: &hints,
        check_file_id_encoding: true,
    };
    let routing = handle_model_based_routing(
        Some(&files),
        read.grants.as_ref(),
        &request,
        &caller().principal,
    )
    .await
    .unwrap();
    let debug = format!("{routing:?}");
    assert!(debug.contains("vertex_ai"));
    assert!(!debug.contains("named-secret"));
    assert!(!debug.contains("private-account"));
    assert!(!debug.contains("secret-document"));
    let pins = files.metadata_pins().unwrap().unwrap();
    assert_eq!(pins.values["api_key"].expose_secret(), "named-secret");
    let account = pins.values["vertex_credentials"].expose_secret();
    assert!(account.contains("private-account"));
    assert!(account.contains("secret-document"));
    let private = format!("{pins:?}");
    assert!(!private.contains("named-secret"));
    assert!(!private.contains("secret-document"));
}

#[tokio::test]
async fn live_file_provider_pins() {
    let source = CONFIG.replace("new-project,", "new-project, api_key: new-key,");
    let Mounted { server, .. } = mount(&source);
    point(install(&server, &source).await.as_ref(), "new");
    let mut read = state(&server.config, &server.shared, Arc::clone(&server.redactor));
    let sdk = Arc::new(Sdk::default());
    let capture = Arc::clone(&sdk);
    read.sdk = capture;
    let routes = Router::new()
        .route(V1_FILE_PATH, get(serve::<ConfigCatalog, ConfigGrants>))
        .with_state(Arc::new(read));
    metadata(&routes, "file-abc?provider=vertex_ai").await;
    metadata(&routes, "file-abc?provider=openai").await;
    metadata(&routes, "file-abc?provider=azure").await;
    let calls = sdk.answers();
    assert_eq!(calls.len(), 3);
    let vertex = calls[0].trusted.as_ref().unwrap();
    assert_eq!(
        vertex.values["vertex_credentials"].expose_secret(),
        "new.json"
    );
    assert_eq!(
        calls[0].kwargs.api_key.as_ref().unwrap().expose_secret(),
        "new-key"
    );
    assert!(!vertex.values.contains_key(SLOT));
    let openai = calls[1].trusted.as_ref().unwrap();
    assert!(!openai.values.contains_key("vertex_credentials"));
    assert_eq!(
        calls[1].kwargs.api_key.as_ref().unwrap().expose_secret(),
        "sk-south"
    );
    assert!(calls[2].trusted.is_none());
    assert!(calls[2].kwargs.api_key.is_none());
}
