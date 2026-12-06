#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{read, read_dir};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::{Principal, SourceKey};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::claude_plugin_policy::{
    DB_NOT_CONNECTED, NameFilter, PluginCaller, PluginObjectPermission, PluginWhere,
    PluginWhereBranch, granted_skills,
};
use betterlite_core::api::claude_plugin_read::PluginManifestFields;
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tower::ServiceExt as _;

use super::auth::{MarketplaceKeyAuth, caller_from, production_key_auth};
use super::error::ClaudePluginAccessError;
use super::store::{ClaudePluginAccessStore, StoredMarketplacePlugin};
use super::{
    ClaudePluginAccessState, MARKETPLACE_PATH, database_store, decode_claude_plugin_access, mount,
    wire,
};
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

mod store;

const ALPHA_MANIFEST: &str = r#"{"name":"plugin-alpha","source":{"source":"github","repo":"org/alpha"},"author":{"name":"Ada","email":"ada@example.com"},"homepage":"https://example.com/alpha","keywords":["one","two"],"category":"dev","domain":"Productivity","namespace":"workflows"}"#;
const BETA_MANIFEST: &str = r#"{"source":{"source":"url","url":"https://example.com/beta.git"}}"#;
const GAMMA_MANIFEST: &str = r#"{"source":{"source":"github","repo":"org/gamma"},"category":null}"#;
const NO_SOURCE_MANIFEST: &str = r#"{"name":"plugin-sourceless"}"#;

const ALPHA_ENTRY: &str = r#"{"name":"plugin-alpha","source":{"source":"github","repo":"org/alpha"},"version":"2.1.0","description":"First plugin","author":{"name":"Ada","email":"ada@example.com"},"homepage":"https://example.com/alpha","keywords":["one","two"],"category":"dev"}"#;
const BETA_ENTRY: &str = r#"{"name":"plugin-beta","source":{"source":"url","url":"https://example.com/beta.git"},"version":"1.0.0"}"#;
const GAMMA_ENTRY: &str =
    r#"{"name":"plugin-gamma","source":{"source":"github","repo":"org/gamma"},"category":null}"#;

const MISSING_AUTH: &str = r#"{"error":{"message":"Authentication Error, No api key passed in.","type":"auth_error","param":"None","code":"401"}}"#;
const NO_DATABASE: &str = r#"{"error":{"message":"No connected db.","type":"no_db_connection","param":null,"code":"400"}}"#;
const KEY_GRANTED: &str = r#"{"token":"sk-granted","object_permission":{"object_permission_id":"perm-granted","skills":["plugin-beta"]}}"#;

const ALL_FILTER: PluginWhere = PluginWhere {
    enabled: None,
    any: None,
};
const ENABLED_FILTER: PluginWhere = PluginWhere {
    enabled: Some(true),
    any: None,
};

#[derive(Default)]
struct FakeState {
    rows: Vec<StoredMarketplacePlugin>,
    filters: Vec<PluginWhere>,
}

struct FakeStore {
    state: Mutex<FakeState>,
    fail: AtomicBool,
    ignore_filters: AtomicBool,
}

impl FakeStore {
    fn new() -> Self {
        Self {
            state: Mutex::new(FakeState::default()),
            fail: AtomicBool::new(false),
            ignore_filters: AtomicBool::new(false),
        }
    }

    fn seed(&self, row: StoredMarketplacePlugin) {
        let mut guard = self.state.lock().expect("the fake store");
        guard.rows.push(row);
        drop(guard);
    }

    fn filters(&self) -> Vec<PluginWhere> {
        let guard = self.state.lock().expect("the fake store");
        guard.filters.clone()
    }
}

fn matches_filter(row: &StoredMarketplacePlugin, filter: &PluginWhere) -> bool {
    if let Some(branches) = filter.any.as_ref() {
        return branches.iter().any(|branch| match branch {
            PluginWhereBranch::Enabled { enabled } => row.enabled == *enabled,
            PluginWhereBranch::Name { name } => name.names.contains(&row.name),
        });
    }
    filter.enabled.is_none_or(|enabled| row.enabled == enabled)
}

#[async_trait]
impl ClaudePluginAccessStore for FakeStore {
    async fn list(&self, filter: &PluginWhere) -> Result<Vec<StoredMarketplacePlugin>, TableError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(TableError::MissingRow);
        }
        let mut guard = self.state.lock().expect("the fake store");
        guard.filters.push(filter.clone());
        let rows = if self.ignore_filters.load(Ordering::SeqCst) {
            guard.rows.clone()
        } else {
            guard
                .rows
                .iter()
                .filter(|row| matches_filter(row, filter))
                .cloned()
                .collect()
        };
        drop(guard);
        Ok(rows)
    }
}

struct FakeKeyAuth {
    caller: Option<PluginCaller>,
}

#[async_trait]
impl MarketplaceKeyAuth for FakeKeyAuth {
    async fn caller(
        &self,
        _key: &SecretString,
    ) -> Result<Option<PluginCaller>, ClaudePluginAccessError> {
        Ok(self.caller.clone())
    }
}

struct RecordingKeyAuth {
    presented: Mutex<Vec<String>>,
}

#[async_trait]
impl MarketplaceKeyAuth for RecordingKeyAuth {
    async fn caller(
        &self,
        key: &SecretString,
    ) -> Result<Option<PluginCaller>, ClaudePluginAccessError> {
        let mut guard = self.presented.lock().expect("the key recorder");
        guard.push(key.expose_secret().to_owned());
        drop(guard);
        Ok(None)
    }
}

struct Reply {
    status: StatusCode,
    text: String,
}

async fn send(application: Router, request: Request<Body>) -> Reply {
    let response = application
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body");
    Reply {
        status,
        text: String::from_utf8(bytes.to_vec()).expect("the response is UTF-8"),
    }
}

fn app(store: Arc<FakeStore>, key_auth: Arc<dyn MarketplaceKeyAuth>) -> Router {
    mount(ClaudePluginAccessState {
        store: Some(store),
        key_auth,
        limits: ApiLimits::default(),
    })
}

async fn call(store: &Arc<FakeStore>, key_auth: Arc<dyn MarketplaceKeyAuth>, path: &str) -> Reply {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .expect("the request builds");
    send(app(Arc::clone(store), key_auth), request).await
}

fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(source)
    .expect("the test config")
}

fn state_with_master(master_key: &str) -> Arc<ServerState> {
    state_for(&config(&format!(
        "general_settings:\n  master_key: {master_key}\n"
    )))
}

fn booted(master_key: &str, public_route: bool) -> Router {
    let mut source = format!("general_settings:\n  master_key: {master_key}\n");
    if public_route {
        source.push_str("  public_routes:\n    - /claude-code/marketplace.json\n");
    }
    router(
        state_for(&config(&source)),
        Arc::new(AtomicBool::new(false)),
        Router::new(),
        Router::new(),
    )
}

async fn booted_call(application: Router, path: &str, authorization: Option<&str>) -> Reply {
    let mut builder = Request::builder().method("GET").uri(path);
    if let Some(value) = authorization {
        builder = builder.header("authorization", value);
    }
    let request = builder.body(Body::empty()).expect("the request builds");
    send(application, request).await
}

fn stored_row(
    name: &str,
    enabled: bool,
    version: Option<&str>,
    description: Option<&str>,
    source: &str,
) -> StoredMarketplacePlugin {
    StoredMarketplacePlugin {
        name: name.to_owned(),
        version: version.map(str::to_owned),
        description: description.map(str::to_owned),
        manifest_json: Some(source.to_owned()),
        enabled,
    }
}

fn marketplace_store() -> Arc<FakeStore> {
    let store = Arc::new(FakeStore::new());
    store.seed(stored_row(
        "plugin-alpha",
        true,
        Some("2.1.0"),
        Some("First plugin"),
        ALPHA_MANIFEST,
    ));
    store.seed(stored_row(
        "plugin-beta",
        false,
        Some("1.0.0"),
        None,
        BETA_MANIFEST,
    ));
    store.seed(stored_row("plugin-gamma", true, None, None, GAMMA_MANIFEST));
    store.seed(stored_row("plugin-broken", true, None, None, "{not json"));
    store.seed(stored_row(
        "plugin-sourceless",
        true,
        None,
        None,
        NO_SOURCE_MANIFEST,
    ));
    store.seed(stored_row("plugin-array", true, None, None, "[]"));
    store
}

fn catalog_body(entries: &[&str]) -> String {
    format!(
        r#"{{"name":"litellm","owner":{{"name":"LiteLLM","email":"support@litellm.ai"}},"plugins":[{}]}}"#,
        entries.join(",")
    )
}

fn granted_caller(fields: &str) -> PluginCaller {
    let decoded: BTreeMap<String, JsonData> =
        serde_json::from_str(fields).expect("the key fields decode");
    let key =
        UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key fixture constructs");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"key-owner","auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    principal.source_key = SourceKey(Some(key));
    PluginCaller {
        principal,
        object_permission: Some(PluginObjectPermission {
            skills: Some(vec!["plugin-beta".to_owned()]),
        }),
        team_object_permission: None,
    }
}

fn fake_key_auth(caller: Option<PluginCaller>) -> Arc<dyn MarketplaceKeyAuth> {
    Arc::new(FakeKeyAuth { caller })
}

fn granted_filter(names: &[&str]) -> PluginWhere {
    let mut filter_names = Vec::with_capacity(names.len());
    for name in names {
        filter_names.push((*name).to_owned());
    }
    PluginWhere {
        enabled: None,
        any: Some(vec![
            PluginWhereBranch::Enabled { enabled: true },
            PluginWhereBranch::Name {
                name: NameFilter {
                    names: filter_names,
                },
            },
        ]),
    }
}

#[rstest]
#[case::public_catalog(None, "/claude-code/marketplace.json", &[ALPHA_ENTRY, GAMMA_ENTRY], ENABLED_FILTER)]
#[case::master_catalog(
    Some("oracle-master"),
    "/claude-code/marketplace.json?key=oracle-master",
    &[ALPHA_ENTRY, BETA_ENTRY, GAMMA_ENTRY],
    ALL_FILTER
)]
#[case::granted_catalog(
    Some("sk-granted"),
    "/claude-code/marketplace.json?key=sk-granted",
    &[ALPHA_ENTRY, BETA_ENTRY, GAMMA_ENTRY],
    granted_filter(&["plugin-beta"])
)]
#[tokio::test]
async fn marketplace_enabled_plugins(
    #[case] key: Option<&str>,
    #[case] path: &str,
    #[case] entries: &[&str],
    #[case] expected_filter: PluginWhere,
) {
    let store = marketplace_store();
    let key_auth = match key {
        Some("oracle-master") => production_key_auth(&state_with_master("oracle-master")),
        Some(_) => fake_key_auth(Some(granted_caller(KEY_GRANTED))),
        None => fake_key_auth(None),
    };
    let reply = call(&store, key_auth, path).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, catalog_body(entries));
    assert_eq!(store.filters(), vec![expected_filter]);
}

#[tokio::test]
async fn rows_the_query_refused_are_dropped() {
    let store = marketplace_store();
    store.ignore_filters.store(true, Ordering::SeqCst);
    let reply = call(&store, fake_key_auth(None), "/claude-code/marketplace.json").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, catalog_body(&[ALPHA_ENTRY, GAMMA_ENTRY]));
    assert_eq!(store.filters(), vec![ENABLED_FILTER]);
}

#[tokio::test]
async fn unrecognized_key_is_rejected_before_the_catalog_is_read() {
    let store = marketplace_store();
    let reply = call(
        &store,
        production_key_auth(&state_with_master("oracle-master")),
        "/claude-code/marketplace.json?key=sk-not-the-master",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(reply.text, NO_DATABASE);
    assert!(store.filters().is_empty());
}

#[tokio::test]
async fn manifest_over_the_limit_is_skipped() {
    let store = Arc::new(FakeStore::new());
    store.seed(stored_row(
        "plugin-large",
        true,
        None,
        None,
        "{\"source\":{}}",
    ));
    let limits = ApiLimits {
        max_json_bytes: 4,
        max_event_bytes: 1024 * 1024,
        max_items: 64 * 1024,
    };
    let stored = Arc::clone(&store);
    let state = ClaudePluginAccessState {
        store: Some(stored),
        key_auth: fake_key_auth(None),
        limits,
    };
    let request = Request::builder()
        .method("GET")
        .uri(MARKETPLACE_PATH)
        .body(Body::empty())
        .expect("the request builds");
    let reply = send(mount(state), request).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, catalog_body(&[]));
    assert_eq!(store.filters(), vec![ENABLED_FILTER]);
}

#[tokio::test]
async fn empty_catalog_is_served() {
    let store = Arc::new(FakeStore::new());
    let reply = call(&store, fake_key_auth(None), "/claude-code/marketplace.json").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, catalog_body(&[]));
}

// the pool is built lazily, so a well-formed URL proves the store without a connection
#[tokio::test]
async fn a_configured_database_gives_the_store() {
    let state = state_for(&config(
        "general_settings:\n  master_key: oracle-master\n  database_url: postgresql://user:pass@127.0.0.1:5432/db\n",
    ));
    assert!(
        database_store(&state).is_some(),
        "a configured database URL gives the real store"
    );
}

#[tokio::test]
async fn route_aliases() {
    let reply = booted_call(
        booted("oracle-master", false),
        MARKETPLACE_PATH,
        Some("Bearer oracle-master"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.text,
        format!(r#"{{"detail":{{"error":"{DB_NOT_CONNECTED}"}}}}"#)
    );
}

#[rstest]
#[case::configured_public(true, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::default_private(false, StatusCode::UNAUTHORIZED)]
#[tokio::test]
async fn auth_missing(#[case] public_route: bool, #[case] status: StatusCode) {
    let reply = booted_call(
        booted("oracle-master", public_route),
        MARKETPLACE_PATH,
        None,
    )
    .await;
    assert_eq!(reply.status, status);
    let expected = if public_route {
        format!(r#"{{"detail":{{"error":"{DB_NOT_CONNECTED}"}}}}"#)
    } else {
        MISSING_AUTH.to_owned()
    };
    assert_eq!(reply.text, expected);
}

#[rstest]
#[case::database_check_first(
    true,
    "/claude-code/marketplace.json?key=sk-not-the-master",
    None,
    StatusCode::INTERNAL_SERVER_ERROR
)]
#[case::stage_rejects_the_bearer(
    false,
    "/claude-code/marketplace.json",
    Some("Bearer sk-not-the-master"),
    StatusCode::BAD_REQUEST
)]
#[tokio::test]
async fn auth_invalid(
    #[case] public_route: bool,
    #[case] path: &str,
    #[case] authorization: Option<&str>,
    #[case] status: StatusCode,
) {
    let reply = booted_call(booted("oracle-master", public_route), path, authorization).await;
    assert_eq!(reply.status, status);
    let expected = if public_route {
        format!(r#"{{"detail":{{"error":"{DB_NOT_CONNECTED}"}}}}"#)
    } else {
        NO_DATABASE.to_owned()
    };
    assert_eq!(reply.text, expected);
}

#[tokio::test]
async fn store_failure_is_the_marketplace_500() {
    let store = marketplace_store();
    store.fail.store(true, Ordering::SeqCst);
    let reply = call(&store, fake_key_auth(None), "/claude-code/marketplace.json").await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.text,
        r#"{"detail":{"error":"Failed to generate marketplace: statement returned no row"}}"#
    );
}

// betterlite authenticates ?key= through the master-key resolver, which needs a configured master key
#[tokio::test]
async fn a_proxy_without_a_master_key_ignores_the_key() {
    let store = Arc::new(FakeStore::new());
    let key_auth = production_key_auth(&state_for(&config("")));
    let reply = call(
        &store,
        key_auth,
        "/claude-code/marketplace.json?key=sk-anything",
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, catalog_body(&[]));
}

#[test]
fn query_decoding_keeps_the_last_key() {
    let query = wire::decode(Some("key=sk-first&other=1&key=sk-last"));
    assert_eq!(
        query
            .key
            .as_ref()
            .expect("the query keeps the last key")
            .expose_secret(),
        "sk-last"
    );
    let empty = wire::decode(Some("key="));
    assert_eq!(
        empty
            .key
            .as_ref()
            .expect("the empty value is kept")
            .expose_secret(),
        ""
    );
    let absent = wire::decode(None);
    assert!(absent.key.is_none());
}

#[tokio::test]
async fn empty_key_is_no_key() {
    let store = Arc::new(FakeStore::new());
    let recorder = Arc::new(RecordingKeyAuth {
        presented: Mutex::new(Vec::new()),
    });
    let concrete = Arc::clone(&recorder);
    let key_auth: Arc<dyn MarketplaceKeyAuth> = concrete;
    let reply = call(&store, key_auth, "/claude-code/marketplace.json?key=").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.text, catalog_body(&[]));
    assert!(
        recorder
            .presented
            .lock()
            .expect("the key recorder")
            .is_empty()
    );
}

#[test]
fn key_grants_become_the_caller_permissions() {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(
        r#"{"token":"sk-granted","object_permission":{"object_permission_id":"perm-key","skills":["plugin-beta"]},"team_object_permission":{"object_permission_id":"perm-team","skills":["plugin-beta","plugin-gamma"]}}"#,
    )
    .expect("the key fields decode");
    let key =
        UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("the key fixture constructs");
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"key-owner","auth_method":"api_key"}"#,
    )
    .expect("the test principal");
    principal.source_key = SourceKey(Some(key));
    let caller = caller_from(principal).expect("the key grants read");
    assert_eq!(
        caller.object_permission,
        Some(PluginObjectPermission {
            skills: Some(vec!["plugin-beta".to_owned()]),
        })
    );
    assert_eq!(
        caller.team_object_permission,
        Some(PluginObjectPermission {
            skills: Some(vec!["plugin-beta".to_owned(), "plugin-gamma".to_owned(),]),
        })
    );
    assert_eq!(
        granted_skills(&caller),
        BTreeSet::from(["plugin-beta".to_owned()])
    );
}

#[test]
fn decoder_reads_the_manifest_fields() {
    let fields = decode_claude_plugin_access(
        br#"{"source":{"repo":"org/repo"},"author":null,"extra":true}"#,
        &ApiLimits::default(),
    )
    .expect("the manifest decodes");
    assert_eq!(
        fields.source,
        Some(Json::Object(IndexMap::from([(
            "repo".to_owned(),
            Json::Text("org/repo".to_owned()),
        )]))),
    );
    assert_eq!(fields.author, Some(Json::Null));
    assert_eq!(fields.homepage, None);
    assert_eq!(fields.keywords, None);
}

#[test]
fn decoder_reads_empty_bytes_as_an_empty_manifest() {
    let fields =
        decode_claude_plugin_access(b"", &ApiLimits::default()).expect("empty bytes decode");
    assert_eq!(fields, PluginManifestFields::default());
}

#[test]
fn decoder_rejects_invalid_json() {
    let error = decode_claude_plugin_access(b"{not json", &ApiLimits::default())
        .expect_err("the bytes are not JSON");
    assert_eq!(
        error.to_string(),
        "the stored plugin manifest is not valid JSON"
    );
}

#[test]
fn decoder_rejects_a_non_object_manifest() {
    let error = decode_claude_plugin_access(b"[]", &ApiLimits::default())
        .expect_err("a list is not a manifest");
    assert_eq!(
        error.to_string(),
        "the stored plugin manifest is not an object"
    );
}

#[test]
fn decoder_rejects_bytes_over_the_limit() {
    let limits = ApiLimits {
        max_json_bytes: 4,
        max_event_bytes: 1024 * 1024,
        max_items: 64 * 1024,
    };
    let error = decode_claude_plugin_access(b"{\"source\":{}}", &limits)
        .expect_err("the manifest is over the limit");
    assert_eq!(
        error.to_string(),
        "the stored plugin manifest is 13 bytes; the maximum is 4"
    );
}

#[test]
fn replays_corpus() {
    let seeds = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/claude_plugin_access");
    let replayed = read_dir(seeds)
        .expect("the corpus directory exists")
        .map(|entry| {
            let seed = read(entry.expect("an entry is readable").path()).expect("a seed reads");
            let _decoded = decode_claude_plugin_access(&seed, &ApiLimits::default());
        })
        .count();
    assert!(replayed >= 8);
}
