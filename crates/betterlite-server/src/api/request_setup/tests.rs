#![cfg(test)]

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, Uri};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::{ConfigError, ConfigLoader};
use betterlite_config::types::Config;
use betterlite_core::api::request_intake::input::RequestIntakeResult;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatRequest;
use betterlite_policy::registry::{PolicyRegistry, RawGuardrails, RawPolicy};
use betterlite_policy::values::{ModelPatterns, PolicyCondition};
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use tracing::Level;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::fmt;

use crate::api::request_intake::{IntakeCaller, replay};
use crate::auth::auth_identity::AuthContext;
use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

use super::{RoutePreparation as _, ServerPreparation, prepare};

const MODEL_LIST: &str = "model_list:\n  - {model_name: g, litellm_params: {model: openai/up, api_base: 'http://127.0.0.1:9/v1', api_key: deployment-key, timeout: 30}}\n";
const CHAT: &str = r#"{"model":"g","messages":[]}"#;

fn document(extra: &str) -> String {
    format!("{MODEL_LIST}{extra}")
}

fn load(extra: &str, env: &[(&str, &str)]) -> Result<Config, ConfigError> {
    let lookup: BTreeMap<String, String> = env
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }.load(&document(extra))
}

fn server(config: &Config) -> Arc<ServerState> {
    let executor =
        chat_executor(config, &BTreeMap::new(), StdRng::seed_from_u64(3)).expect("the executor");
    let shared = shared(
        Arc::clone(&executor.model_cost),
        executor.client.clone(),
        BTreeMap::new(),
    )
    .expect("the shared state");
    Arc::new(ServerState::new(
        config,
        Arc::new(executor),
        Arc::new(shared),
    ))
}

fn state(extra: &str) -> Arc<ServerState> {
    server(&load(extra, &[]).expect("the config loads"))
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("key fields");
    UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a key record")
}

fn auth_for(key: UserAPIKeyAuth) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::ServiceAccount,
            subject: String::new(),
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

fn headers_of(headers: &[(&str, &str)]) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
            HeaderValue::from_bytes(value.as_bytes()).expect("a header value"),
        );
    }
    map
}

fn caller(
    server: &Arc<ServerState>,
    auth: &AuthContext,
    headers: &[(&str, &str)],
    client_host: Option<&str>,
) -> IntakeCaller {
    IntakeCaller {
        server: Some(Arc::clone(server)),
        auth: Some(auth.clone()),
        uri: Uri::from_static("/v1/chat/completions"),
        headers: headers_of(headers),
        host: Some("proxy.local".to_owned()),
        client_host: client_host.map(str::to_owned),
        event_recorder: None,
        tasks: None,
    }
}

fn prepared(intake_caller: &IntakeCaller, body: &str) -> (ChatRequest, RequestIntakeResult) {
    let request = ChatRequest::parse(body.as_bytes()).expect("the chat request");
    let server = intake_caller
        .server
        .as_deref()
        .expect("the caller's server");
    let result = prepare(server, intake_caller, body.as_bytes()).expect("the request prepares");
    let chat = replay(&result, &request).expect("chat replays the prepared data");
    (chat, result)
}

fn slot(result: &RequestIntakeResult) -> &IndexMap<String, Json> {
    match result.data.get(result.metadata_variable_name.as_str()) {
        Some(Json::Object(map)) => map,
        _ => panic!("the metadata slot is an object"),
    }
}

fn text<'map>(map: &'map IndexMap<String, Json>, name: &str) -> Option<&'map str> {
    match map.get(name) {
        Some(Json::Text(value)) => Some(value),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

fn texts<'map>(map: &'map IndexMap<String, Json>, name: &str) -> Vec<&'map str> {
    match map.get(name) {
        Some(Json::List(items)) => items
            .iter()
            .filter_map(|item| match item {
                Json::Text(value) => Some(value.as_str()),
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
                    None
                }
            })
            .collect(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_))
        | None => Vec::new(),
    }
}

fn object<'map>(map: &'map IndexMap<String, Json>, name: &str) -> &'map IndexMap<String, Json> {
    match map.get(name) {
        Some(Json::Object(value)) => value,
        _ => panic!("{name} is an object"),
    }
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Captured {
    fn contents(&self) -> String {
        let bytes = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        String::from_utf8(bytes.to_vec()).expect("the captured log lines are UTF-8")
    }
}

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn capture_logs() -> (Captured, DefaultGuard) {
    let captured = Captured::default();
    let writer = captured.clone();
    let subscriber = fmt()
        .with_writer(move || writer.clone())
        .with_max_level(Level::TRACE)
        .with_ansi(false)
        .finish();
    (captured, set_default(subscriber))
}

fn policy(guardrail: &str, model: Option<&str>) -> RawPolicy {
    RawPolicy {
        inherit: None,
        description: None,
        guardrails: Some(RawGuardrails::Add(vec![guardrail.to_owned()])),
        condition: model.map(|pattern| PolicyCondition {
            model: Some(ModelPatterns::One(pattern.to_owned())),
        }),
        pipeline: None,
    }
}

fn registry(entries: Vec<(&str, RawPolicy)>) -> PolicyRegistry {
    let mut registry = PolicyRegistry::default();
    let policies = entries
        .into_iter()
        .map(|(name, policy)| (name.to_owned(), policy))
        .collect();
    registry.load_policies(policies).expect("the policies load");
    registry
}

const ALL_LEVELS_KEY: &str = r#"{"api_key":"sk-order","metadata":{"guardrails":["key-g"],"policies":["key-policy"]},"team_metadata":{"guardrails":["team-g","key-g"],"policies":["team-policy"]},"project_metadata":{"guardrails":["project-g"],"policies":["project-policy"]}}"#;
const KEY_ONLY_KEY: &str =
    r#"{"api_key":"sk-order","metadata":{"guardrails":["key-g"],"policies":["key-policy"]}}"#;

fn order_registry() -> PolicyRegistry {
    registry(vec![
        ("key-policy", policy("key-pg", None)),
        ("team-policy", policy("team-pg", None)),
        ("project-policy", policy("project-pg", None)),
    ])
}

// key guardrails and policies come first, then team, then project, deduplicated
#[rstest]
#[case::all_levels(
    ALL_LEVELS_KEY,
    &["key-g", "team-g", "project-g", "key-pg", "project-pg", "team-pg"],
    &["key-policy", "team-policy", "project-policy"]
)]
#[case::key_only(KEY_ONLY_KEY, &["key-g", "key-pg"], &["key-policy"])]
fn team_project_metadata_order(
    #[case] principal: &str,
    #[case] guardrails: &[&str],
    #[case] policies: &[&str],
) {
    let server = state("");
    server.request_setup.set_policies(order_registry());
    let call = caller(&server, &auth_for(key(principal)), &[], None);
    let (_, result) = prepared(&call, CHAT);
    let metadata = slot(&result);
    assert_eq!(texts(metadata, "guardrails"), guardrails);
    assert_eq!(texts(metadata, "applied_policies"), policies);
}

const KEY_ALIAS_KEY: &str = r#"{"api_key":"sk-alias","aliases":{"alias-src":"alias-dst"}}"#;
const TEAM_ALIAS_KEY: &str = r#"{"api_key":"sk-alias","team_model_aliases":{"alias-src":"team-dst"},"aliases":{"team-dst":"key-dst"}}"#;

fn alias_registry() -> PolicyRegistry {
    registry(vec![
        ("p1", policy("pre-g", Some("alias-src"))),
        ("p2", policy("post-g", Some("alias-dst"))),
        ("p3", policy("final-g", Some("key-dst"))),
    ])
}

// the policy engine reads the model before the team and key aliases rewrite it
#[rstest]
#[case::key_alias(
    KEY_ALIAS_KEY,
    r#"{"model":"alias-src","messages":[],"policies":["p1","p2"]}"#,
    "alias-dst"
)]
#[case::team_then_key_alias(
    TEAM_ALIAS_KEY,
    r#"{"model":"alias-src","messages":[],"policies":["p1","p3"]}"#,
    "key-dst"
)]
fn alias_after_policy(#[case] principal: &str, #[case] body: &str, #[case] expected_model: &str) {
    let server = state("");
    server.request_setup.set_policies(alias_registry());
    let call = caller(&server, &auth_for(key(principal)), &[], None);
    let (request, result) = prepared(&call, body);
    assert_eq!(request.model.as_deref(), Some(expected_model));
    assert_eq!(text(&result.data, "model"), Some(expected_model));
    let metadata = slot(&result);
    assert_eq!(texts(metadata, "applied_policies"), ["p1"]);
    assert_eq!(texts(metadata, "guardrails"), ["pre-g"]);
}

const CREDENTIAL_KEY: &str = r#"{"api_key":"sk-cred-user","aliases":{"g":"team-g"},"project_metadata":{"model_config":{"g":{"openai":{"litellm_credentials":"cred-openai"}}}}}"#;
const CREDENTIAL_EXTRA: &str = "litellm_settings:\n  enable_model_config_credential_overrides: true\ncredential_list:\n  - credential_name: cred-openai\n    credential_info: {provider: openai}\n    credential_values: {api_key: sk-cred, api_base: 'https://cred.example/v1'}\n";

// the override runs after the safe view, so the snapshot keeps no copied credential
#[rstest]
#[case::enabled(CREDENTIAL_EXTRA, true)]
#[case::disabled("", false)]
fn credential_override_after_ff29(#[case] extra: &str, #[case] applied: bool) {
    let server = state(extra);
    let call = caller(&server, &auth_for(key(CREDENTIAL_KEY)), &[], None);
    let (_, result) = prepared(&call, CHAT);
    assert_eq!(text(&result.data, "model"), Some("team-g"));
    let snapshot = object(object(&result.data, "proxy_server_request"), "body");
    assert!(!snapshot.contains_key("api_key"));
    assert!(!snapshot.contains_key("api_base"));
    if applied {
        assert_eq!(text(&result.data, "api_key"), Some("sk-cred"));
        assert_eq!(
            text(&result.data, "api_base"),
            Some("https://cred.example/v1")
        );
    } else {
        assert!(!result.data.contains_key("api_key"));
        assert!(!result.data.contains_key("api_base"));
    }
}

const ROUTE_KEY: &str = r#"{"api_key":"hashed-route-key","key_alias":"route-alias"}"#;
const ROUTE_BODY: &str =
    r#"{"model":"g","query":"q","documents":["a","b"],"litellm_call_id":"route-call"}"#;

// a handler-level route hands its own body, so the key's facts land beside fields no chat request has
#[test]
fn route_preparation_adds_the_key_hash_and_keeps_the_body() {
    let server = state("");
    let mut call = caller(&server, &auth_for(key(ROUTE_KEY)), &[], None);
    call.uri = Uri::from_static("/v1/rerank");
    let preparation = ServerPreparation {
        server: Arc::clone(&server),
    };
    let data = preparation
        .prepare(&call, ROUTE_BODY.as_bytes())
        .expect("the route data");
    let metadata = object(&data, "metadata");
    assert_eq!(
        text(metadata, "user_api_key_hash"),
        Some("hashed-route-key")
    );
    assert_eq!(text(metadata, "user_api_key_alias"), Some("route-alias"));
    assert_eq!(text(&data, "query"), Some("q"));
    assert_eq!(texts(&data, "documents"), ["a", "b"]);
    assert_eq!(text(&data, "litellm_call_id"), Some("route-call"));
}

const GUARDRAIL_KEY: &str = r#"{"api_key":"sk-guard"}"#;
const GUARDRAIL_BODY: &str = r#"{"model":"g","messages":[],"guardrails":["req-g"]}"#;

// the intake pass moved the body guardrails into metadata, so the tail restores and appends them once
#[test]
fn restores_request_guardrails() {
    let server = state("");
    let call = caller(&server, &auth_for(key(GUARDRAIL_KEY)), &[], None);
    let (_, result) = prepared(&call, GUARDRAIL_BODY);
    assert_eq!(texts(slot(&result), "guardrails"), ["req-g"]);
}

const DEBUG_KEY: &str = r#"{"api_key":"sk-debug"}"#;
const DEBUG_RECORD: &str = "[PROXY] returned data from litellm_pre_call_utils";

// the diagnostic logs the model, so the raw Authorization header in secret_fields never reaches the log
#[test]
fn the_debug_record_hides_raw_headers() {
    let (logs, _guard) = capture_logs();
    let server = state("");
    let headers = [("authorization", "Bearer sk-raw-header")];
    let call = caller(&server, &auth_for(key(DEBUG_KEY)), &headers, None);
    let (_, result) = prepared(&call, CHAT);
    assert_eq!(text(&result.data, "model"), Some("g"));
    let secrets = object(object(&result.data, "secret_fields"), "raw_headers");
    assert_eq!(text(secrets, "authorization"), Some("Bearer sk-raw-header"));
    let record = logs.contents();
    assert_eq!(
        record.matches(DEBUG_RECORD).count(),
        2,
        "both preparation stages log the diagnostic: {record}"
    );
    assert!(!record.contains("sk-raw-header"), "{record}");
}

const ENFORCED_CREDENTIAL_EXTRA: &str = "general_settings:\n  enforced_params: [api_key]\nlitellm_settings:\n  enable_model_config_credential_overrides: true\ncredential_list:\n  - credential_name: cred-openai\n    credential_info: {provider: openai}\n    credential_values: {api_key: sk-cred}\n";
const ENFORCED_ONLY_EXTRA: &str = "general_settings:\n  enforced_params: [api_key]\n";

// the enforced-param check runs after the credential copy, so the copied api_key satisfies it
#[test]
fn enforced_param_after_credential_override() {
    let server = state(ENFORCED_CREDENTIAL_EXTRA);
    let call = caller(&server, &auth_for(key(CREDENTIAL_KEY)), &[], None);
    let (_, result) = prepared(&call, CHAT);
    assert_eq!(text(&result.data, "api_key"), Some("sk-cred"));
}

// a missing enforced param is a 400 that names the param
#[test]
fn enforced_param_missing_is_a_400() {
    let server = state(ENFORCED_ONLY_EXTRA);
    let call = caller(&server, &auth_for(key(CREDENTIAL_KEY)), &[], None);
    let target = call.server.as_deref().expect("the caller's server");
    let Err(failure) = prepare(target, &call, CHAT.as_bytes()) else {
        panic!("the enforced param must fail");
    };
    assert_eq!(failure.status, StatusCode::BAD_REQUEST);
    assert_eq!(failure.error_type, "invalid_request_error");
    assert_eq!(failure.param.as_deref(), Some("api_key"));
}

const SPEECH_KEY: &str = r#"{"api_key":"hashed-route-key"}"#;
const SPEECH_BODY: &str = r#"{"model":"g","input":"hello","voice":"alloy"}"#;

// a handler-level route's preparation writes the key's facts into the metadata and keeps the body's own fields
#[test]
fn speech_keeps_body_and_key_hash() {
    let server = state("");
    let mut call = caller(&server, &auth_for(key(SPEECH_KEY)), &[], None);
    call.uri = Uri::from_static("/v1/audio/speech");
    let preparation = ServerPreparation {
        server: Arc::clone(&server),
    };
    let data = preparation
        .prepare(&call, SPEECH_BODY.as_bytes())
        .expect("the route data prepares");
    assert_eq!(text(&data, "input"), Some("hello"));
    assert_eq!(text(&data, "voice"), Some("alloy"));
    let metadata = object(&data, "metadata");
    assert_eq!(
        text(metadata, "user_api_key_hash"),
        Some("hashed-route-key")
    );
}

#[derive(Debug)]
enum Expect {
    Applied(&'static str),
    Invalid,
    Unsupported(&'static str),
}

const SETTINGS_KEY: &str = r#"{"api_key":"sk-settings"}"#;

fn assert_settings_case(
    extra: &str,
    env: &[(&str, &str)],
    header: Option<&str>,
    client_host: Option<&str>,
    expected: Expect,
) {
    match (load(extra, env), expected) {
        (Ok(config), Expect::Applied(want)) => {
            let headers: Vec<(&str, &str)> =
                header.map_or_else(Vec::new, |value| vec![("x-forwarded-for", value)]);
            let auth = auth_for(key(SETTINGS_KEY));
            let loaded = server(&config);
            let call = caller(&loaded, &auth, &headers, client_host);
            let (_, result) = prepared(&call, CHAT);
            assert_eq!(text(slot(&result), "requester_ip_address"), Some(want));
        }
        (Err(ConfigError::Yaml { .. }), Expect::Invalid) => {}
        (Err(ConfigError::Unsupported { paths }), Expect::Unsupported(want)) => {
            assert_eq!(paths, vec![want.to_owned()]);
        }
        (other, want) => panic!("{want:?} expected, got {other:?}"),
    }
}

// general_settings.use_x_forwarded_for is an optional bool: exactly true takes the header, everything else keeps the peer
#[rstest]
#[case::forwarded_for_enabled(
    "general_settings:\n  use_x_forwarded_for: true\n",
    &[],
    Some("203.0.113.7"),
    Some("10.0.0.5"),
    Expect::Applied("203.0.113.7")
)]
#[case::forwarded_for_enabled_without_header(
    "general_settings:\n  use_x_forwarded_for: true\n",
    &[],
    None,
    Some("10.0.0.5"),
    Expect::Applied("10.0.0.5")
)]
#[case::forwarded_for_unset(
    "",
    &[],
    Some("203.0.113.7"),
    Some("10.0.0.5"),
    Expect::Applied("10.0.0.5")
)]
#[case::forwarded_for_false(
    "general_settings:\n  use_x_forwarded_for: false\n",
    &[],
    Some("203.0.113.7"),
    Some("10.0.0.5"),
    Expect::Applied("10.0.0.5")
)]
#[case::forwarded_for_null(
    "general_settings:\n  use_x_forwarded_for: null\n",
    &[],
    Some("203.0.113.7"),
    Some("10.0.0.5"),
    Expect::Applied("10.0.0.5")
)]
#[case::forwarded_for_ignores_an_unreferenced_variable(
    "general_settings:\n  use_x_forwarded_for: true\n",
    &[("FORWARDED_FOR_TEST", "false")],
    Some("203.0.113.7"),
    Some("10.0.0.5"),
    Expect::Applied("203.0.113.7")
)]
#[case::forwarded_for_no_addresses(
    "general_settings:\n  use_x_forwarded_for: true\n",
    &[],
    None,
    None,
    Expect::Applied("")
)]
#[case::forwarded_for_number(
    "general_settings:\n  use_x_forwarded_for: 1\n",
    &[],
    None,
    None,
    Expect::Invalid
)]
#[case::forwarded_for_list(
    "general_settings:\n  use_x_forwarded_for: [true]\n",
    &[],
    None,
    None,
    Expect::Invalid
)]
#[case::forwarded_for_with_unknown_sibling(
    "general_settings:\n  use_x_forwarded_for: true\n  use_forwarded_for: true\n",
    &[],
    None,
    None,
    Expect::Unsupported("general_settings.use_forwarded_for")
)]
fn loads_settings(
    #[case] extra: &str,
    #[case] env: &[(&str, &str)],
    #[case] header: Option<&str>,
    #[case] client_host: Option<&str>,
    #[case] expected: Expect,
) {
    assert_settings_case(extra, env, header, client_host, expected);
}
