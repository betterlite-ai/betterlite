#![cfg(test)]

use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_models::decisions::Json;
use http::HeaderValue;
use http::header::{HOST, HeaderMap, HeaderName};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::agent_policy::inference::InferenceModelKind;
use crate::auth_admission::destinations::{
    DESTINATION_RESOLUTION_FAILED, safe_headers, seed_request_destinations,
};
use crate::auth_admission::error::{AdmissionFailure, MANAGED_ROUTE_DENIED};
use crate::auth_admission::input::AdmissionOutcome;
use crate::auth_admission::managed::{AuthorizedBody, authorized_body};
use crate::auth_admission::principal::{PrincipalRequest, resolve_request_principal};
use crate::auth_admission::redis_cache::SpendCounterRedisSource as _;
use crate::auth_errors::handler::{HandlerError, OUTAGE_USER_ID};
use crate::auth_identity::roles::AuthMethod;
use crate::central_auth_checks::error::CentralChecksError;
use crate::managed_admission::error::AdmissionError;
use crate::trusted_network::cidr::CidrRanges;

use self::support::{
    DummyRedis, Fixture, RedisSource, World, body_request, json_object, key, managed_policy,
    no_db_exception, resolver,
};

mod support;

const PLAIN_KEY: &str = r#"{"user_id":"user-1","api_key":"sk-test"}"#;

fn principal_request<'request>(
    headers: &'request HeaderMap,
    ranges: Option<&'request CidrRanges>,
) -> PrincipalRequest<'request> {
    PrincipalRequest {
        peer: Some("10.1.2.3"),
        scheme: "http",
        headers,
        trusted_proxy_ranges: ranges,
    }
}

#[derive(Clone, Default)]
struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

impl io::Write for CapturedLogs {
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

impl MakeWriter<'_> for CapturedLogs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

impl CapturedLogs {
    fn text(&self) -> String {
        String::from_utf8(
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone(),
        )
        .expect("the captured logs are UTF-8")
    }
}

fn capture_logs() -> (CapturedLogs, DefaultGuard) {
    let logs = CapturedLogs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::TRACE)
        .with_writer(logs.clone())
        .finish();
    (logs, set_default(subscriber))
}

#[tokio::test]
async fn route_then_normalization() {
    let world = World::default();
    let denied = key(r#"{"api_key":"sk-test","allowed_routes":["/v1/models"]}"#);
    let mut fixture = Fixture::new(denied);
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("the route is outside the key's allowed routes");
    assert!(matches!(error, AdmissionFailure::Route(_)));
    assert!(
        world.events().is_empty(),
        "the route check runs before normalization"
    );
    assert!(
        world.logs().is_empty(),
        "a pre-try failure never reaches B757"
    );

    let allowed_world = World::default();
    let allowed = key(r#"{"api_key":"sk-test","allowed_routes":["/v1/chat/completions"]}"#);
    let mut allowed_fixture = Fixture::new(allowed);
    allowed_fixture
        .authorize(&allowed_world, false)
        .await
        .expect("the route is allowed");
    // the post-checks end-user fallback extracts the request's raw id after the checks ran
    assert_eq!(
        allowed_world.events(),
        vec![
            String::from("normalize"),
            String::from("resolve_alias"),
            String::from("checks:false"),
            String::from("raw"),
        ]
    );
}

#[tokio::test]
async fn pre_try_errors_bypass_handler() {
    let world = World::default();
    world.fail_normalize("normalize");
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("normalization fails");
    assert!(matches!(error, AdmissionFailure::Model(_)));
    assert_eq!(world.events(), vec![String::from("normalize")]);
    assert!(world.hook_requests().is_empty());
    assert!(world.logs().is_empty());

    let alias_world = World::default();
    alias_world.fail_normalize("resolve_alias");
    let mut alias_fixture = Fixture::new(key(PLAIN_KEY));
    let alias_error = alias_fixture
        .authorize(&alias_world, false)
        .await
        .err()
        .expect("the alias rewrite fails");
    assert!(matches!(alias_error, AdmissionFailure::Model(_)));
    assert_eq!(
        alias_world.events(),
        vec![String::from("normalize"), String::from("resolve_alias")]
    );
    assert!(alias_world.hook_requests().is_empty());
}

#[tokio::test]
async fn managed_store_optional() {
    let world = World::default();
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    fixture
        .authorize(&world, false)
        .await
        .expect("an ordinary key needs no managed store");
    assert!(!world.events().iter().any(|event| event == "admit"));

    let agent_world = World::default();
    let mut agent_fixture = Fixture::new(key(r#"{"api_key":"sk-test","agent_id":""}"#));
    agent_fixture
        .authorize(&agent_world, false)
        .await
        .expect("an empty agent id still admits");
    assert!(agent_world.events().iter().any(|event| event == "admit"));
}

#[tokio::test]
async fn missing_managed_port_skips_plain_token() {
    let world = World::default();
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    fixture.managed_port = false;
    let outcome = fixture
        .authorize(&world, false)
        .await
        .expect("an ordinary key needs no managed port");
    assert!(matches!(outcome, AdmissionOutcome::Proceed));
    let events = world.events();
    assert!(
        !events.iter().any(|event| event == "admit"),
        "no port means no admit call: {events:?}"
    );
    assert!(
        events.iter().any(|event| event == "checks:false"),
        "the central checks still run: {events:?}"
    );
}

#[tokio::test]
async fn missing_managed_port_refuses_agent_token() {
    let world = World::default();
    // the empty string is a present agent_id, and LiteLLM's `is not None` admits it to the managed path
    let mut fixture = Fixture::new(key(r#"{"api_key":"sk-test","agent_id":""}"#));
    fixture.managed_port = false;
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("an agent token without a managed port is refused");
    let AdmissionFailure::Handled(HandlerError::Rejected(raised)) = error else {
        panic!("the missing-port refusal is answered by B757");
    };
    assert_eq!(raised.failure.exception().code, "503");
    assert_eq!(
        raised.failure.exception().message,
        "Managed agent policy requires a database"
    );
    assert!(
        !world
            .events()
            .iter()
            .any(|event| event.starts_with("checks:")),
        "the refusal lands before the central checks"
    );
    assert!(world.checks_bodies().is_empty());
}

#[tokio::test]
async fn missing_managed_port_refuses_invocation_target() {
    let world = World::default();
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    fixture.body = json_object(r#"{"model":"a2a/agent-7"}"#);
    fixture.managed_port = false;
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("an invocation target without a managed port is refused");
    let AdmissionFailure::Handled(HandlerError::Rejected(raised)) = error else {
        panic!("the missing-port refusal is answered by B757");
    };
    assert_eq!(raised.failure.exception().code, "503");
    assert_eq!(
        raised.failure.exception().message,
        "Managed agent policy requires a database"
    );
    assert!(
        !world
            .events()
            .iter()
            .any(|event| event.starts_with("checks:")),
        "the refusal lands before the central checks"
    );
    assert!(world.checks_bodies().is_empty());
}

#[tokio::test]
async fn actor_admit_before_route_gate() {
    let world = World::default();
    let mut token = key(r#"{"api_key":"sk-test","agent_id":"agent-1"}"#);
    token.extra.managed_agent_policy = Some(managed_policy());
    let mut fixture = Fixture::new(token);
    fixture.method = Some("GET");
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("the managed route is rejected");
    let AdmissionFailure::Handled(HandlerError::Rejected(raised)) = error else {
        panic!("the route gate is answered by B757");
    };
    assert_eq!(raised.failure.exception().code, "403");
    assert_eq!(raised.failure.exception().message, MANAGED_ROUTE_DENIED);
    let events = world.events();
    assert!(
        events.iter().any(|event| event == "admit"),
        "the actor is admitted before the route gate: {events:?}"
    );
    assert!(
        events.iter().any(|event| event == "failure_hook"),
        "the route gate rejection is answered through B757: {events:?}"
    );
    assert!(
        !events.iter().any(|event| event.starts_with("checks:")),
        "the common checks never run after the route gate: {events:?}"
    );
}

#[tokio::test]
async fn admission_refusal_http_error() {
    let world = World::default();
    world.refuse_admission(AdmissionError {
        status: 403,
        detail: String::from("the managed agent is disabled"),
    });
    let mut fixture = Fixture::new(key(r#"{"api_key":"sk-test","agent_id":"agent-1"}"#));
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("the admission is refused");
    let AdmissionFailure::Handled(HandlerError::Rejected(raised)) = error else {
        panic!("an admission refusal is answered by B757");
    };
    assert_eq!(raised.failure.exception().code, "403");
    assert_eq!(
        raised.failure.exception().message,
        "the managed agent is disabled"
    );
    assert!(
        !world
            .events()
            .iter()
            .any(|event| event.starts_with("checks:"))
    );
}

#[test]
fn managed_input_precedence() {
    let world = World::default();
    world.set_resolved_model("precedence-model");
    let body = json_object(r#"{"model":"body-model"}"#);
    let query = json_object(r#"{"model":"query-model"}"#);
    let resolve = resolver(&world);
    let mut request = body_request(&body, &query, &resolve);
    request.cli_model = Some("cli-model");
    request.path_model = Some("path-model");
    request.path_model_name = Some("name-model");
    let authorized = authorized_body(&request, true)
        .expect("the managed body builds")
        .expect("a managed caller has an authorized body");
    let resolutions = world.resolutions();
    assert_eq!(resolutions[0].body.as_deref(), Some("body-model"));
    assert_eq!(resolutions[0].cli.as_deref(), Some("cli-model"));
    assert_eq!(resolutions[0].endpoint.as_deref(), Some("path-model"));
    assert_eq!(resolutions[0].kind, InferenceModelKind::Completion);
    assert_eq!(
        authorized.get("model"),
        Some(&Json::Text(String::from("precedence-model")))
    );

    let mut empty_path = body_request(&body, &query, &resolve);
    empty_path.path_model = Some("");
    empty_path.path_model_name = Some("name-model");
    authorized_body(&empty_path, true)
        .expect("the name fallback builds")
        .expect("a managed caller has an authorized body");
    assert_eq!(
        world.resolutions()[1].endpoint.as_deref(),
        Some("name-model")
    );
}

#[test]
fn managed_query_model_precedence() {
    let world = World::default();
    let body = json_object(r#"{"model":"body-model"}"#);
    let query = json_object(r#"{"model":"query-model"}"#);
    let resolve = resolver(&world);
    let request = AuthorizedBody {
        route: "/v1/embeddings",
        body: &body,
        cli_model: None,
        path_model: None,
        path_model_name: None,
        query: &query,
        resolve_model: &resolve,
    };
    authorized_body(&request, true)
        .expect("the query model resolves")
        .expect("a managed caller has an authorized body");
    let resolutions = world.resolutions();
    assert_eq!(resolutions[0].body.as_deref(), Some("body-model"));
    assert_eq!(resolutions[0].endpoint.as_deref(), Some("query-model"));
}

#[tokio::test]
async fn target_before_common_checks() {
    let world = World::default();
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    fixture.body = json_object(r#"{"model":"a2a/agent-7"}"#);
    fixture
        .authorize(&world, false)
        .await
        .expect("the invocation prepares");
    let events = world.events();
    let prepare = events
        .iter()
        .position(|event| event == "prepare:agent-7:true")
        .expect("the invocation target is prepared");
    let checks = events
        .iter()
        .position(|event| event == "checks:false")
        .expect("the checks run");
    assert!(
        prepare < checks,
        "the invocation is prepared before the checks: {events:?}"
    );
    assert_eq!(world.checks_bodies().len(), 1);
}

#[rstest]
#[case::absent(None, true)]
#[case::null(Some(Json::Null), true)]
#[case::message_send(Some(Json::Text(String::from("message/send"))), true)]
#[case::message_stream(Some(Json::Text(String::from("message/stream"))), true)]
#[case::send_message(Some(Json::Text(String::from("SendMessage"))), true)]
#[case::send_streaming(Some(Json::Text(String::from("SendStreamingMessage"))), true)]
#[case::other_method(Some(Json::Text(String::from("GET"))), false)]
#[case::number(Some(Json::Number(serde_json::Number::from(5_i64))), false)]
#[case::boolean(Some(Json::Bool(true)), false)]
#[tokio::test]
async fn billable_method_literals(#[case] method: Option<Json>, #[case] billable: bool) {
    let world = World::default();
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    fixture.body = json_object(r#"{"model":"a2a/agent-1"}"#);
    if let Some(value) = method {
        assert!(fixture.body.insert(String::from("method"), value).is_none());
    }
    fixture
        .authorize(&world, false)
        .await
        .expect("the invocation prepares");
    let expected = format!("prepare:agent-1:{billable}");
    assert!(
        world.events().iter().any(|event| event == &expected),
        "{expected}"
    );
}

#[tokio::test]
async fn common_checks_once_force_flag() {
    let world = World::default();
    let mut token = key(PLAIN_KEY);
    token.extra.managed_agent_policy = Some(managed_policy());
    let mut fixture = Fixture::new(token);
    fixture.force_virtual_key_checks = true;
    let outcome = fixture
        .authorize(&world, false)
        .await
        .expect("the checks pass");
    assert!(matches!(outcome, AdmissionOutcome::Proceed));
    assert_eq!(world.checks_forces(), vec![true]);
    assert_eq!(world.checks_bodies().len(), 1);
    assert_eq!(
        world.checks_bodies()[0].get("model"),
        Some(&Json::Text(String::from("managed-model")))
    );
    let checks = world
        .events()
        .iter()
        .filter(|event| event.starts_with("checks:"))
        .count();
    assert_eq!(checks, 1);
}

#[tokio::test]
async fn original_data_on_error() {
    let world = World::default();
    world.fail_checks(CentralChecksError::other(String::from(
        "the checks reject the request",
    )));
    let mut token = key(PLAIN_KEY);
    token.extra.managed_agent_policy = Some(managed_policy());
    let mut fixture = Fixture::new(token);
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("the checks fail");
    assert!(matches!(error, AdmissionFailure::Handled(_)));
    assert_eq!(
        world.checks_bodies()[0].get("model"),
        Some(&Json::Text(String::from("managed-model")))
    );
    assert_eq!(
        world.hook_requests()[0].get("model"),
        Some(&Json::Text(String::from("gpt-4")))
    );
    assert!(!world.hook_requests()[0].contains_key("checks_ran"));
}

#[tokio::test]
async fn recovered_identity_returns_early() {
    let world = World::default();
    world.fail_checks(CentralChecksError::Proxy(Box::new(no_db_exception())));
    world.set_raw(Some("raw-user"));
    world.set_resolved(Some("validated-user"));
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    let outcome = fixture
        .authorize(&world, true)
        .await
        .expect("the outage recovers");
    let AdmissionOutcome::Recovered(identity) = outcome else {
        panic!("the handler recovered the identity");
    };
    assert_eq!(identity.view.token.user_id.as_deref(), Some(OUTAGE_USER_ID));
    assert_eq!(world.raw_calls(), 0, "recovery skips the fallback");
    assert_eq!(world.resolve_calls(), 0);
}

#[rstest]
#[case::named(String::from("end-user-1"))]
#[case::empty(String::new())]
#[tokio::test]
async fn existing_end_user_skips(#[case] existing: String) {
    let world = World::default();
    world.set_raw(Some("raw-user"));
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    fixture.token.view.end_user_id = Some(existing.clone());
    fixture
        .authorize(&world, false)
        .await
        .expect("the existing id authorizes");
    assert_eq!(world.raw_calls(), 0, "an existing id skips extraction");
    assert_eq!(world.resolve_calls(), 0);
    assert_eq!(fixture.token.view.end_user_id, Some(existing));
}

#[tokio::test]
async fn null_resolution_no_assignment() {
    let world = World::default();
    world.set_raw(Some("raw-user"));
    world.set_resolved(None);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","metadata":{"end_user_budget_id":"budget-9"}}"#,
    ));
    fixture
        .authorize(&world, false)
        .await
        .expect("the request authorizes");
    assert_eq!(
        world.resolve_args(),
        vec![(
            Some(String::from("raw-user")),
            Some(String::from("budget-9")),
        )]
    );
    assert!(fixture.token.view.end_user_id.is_none());
}

#[tokio::test]
async fn fallback_error_outside_catch() {
    let world = World::default();
    world.set_raw(Some("raw-user"));
    world.fail_resolve(CentralChecksError::http(
        String::from("no such end user"),
        400,
    ));
    let mut fixture = Fixture::new(key(PLAIN_KEY));
    let error = fixture
        .authorize(&world, false)
        .await
        .err()
        .expect("the fallback fails");
    assert!(matches!(error, AdmissionFailure::EndUser(_)));
    assert!(
        world.hook_requests().is_empty(),
        "the fallback never reaches B757"
    );
    assert!(world.logs().is_empty());
    assert!(
        world.events().iter().any(|event| event == "checks:false"),
        "the checks run before the fallback"
    );
}

#[test]
fn cidrs_gate_forwarded_for() {
    let token = key(PLAIN_KEY);
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-forwarded-for"),
        HeaderValue::from_static("203.0.113.9"),
    );
    headers.insert(HOST, HeaderValue::from_static("api.example.com"));
    let untrusted = principal_request(&headers, None);
    let principal = resolve_request_principal(&untrusted, &token);
    assert_eq!(principal.network.client_ip.as_deref(), Some("10.1.2.3"));
    assert!(!principal.network.via_trusted_proxy);
    assert_eq!(principal.network.host.as_deref(), Some("api.example.com"));

    let ranges = CidrRanges::List(vec![String::from("10.0.0.0/8")]);
    let trusted = principal_request(&headers, Some(&ranges));
    let trusted_principal = resolve_request_principal(&trusted, &token);
    assert_eq!(
        trusted_principal.network.client_ip.as_deref(),
        Some("203.0.113.9")
    );
    assert!(trusted_principal.network.via_trusted_proxy);
}

#[test]
fn jwt_claims_truthiness() {
    let mut token = key(PLAIN_KEY);
    token.extra.jwt_claims = Some(Payload(BTreeMap::new()));
    let headers = HeaderMap::new();
    let request = principal_request(&headers, None);
    assert_eq!(
        resolve_request_principal(&request, &token).auth_method,
        AuthMethod::ApiKey
    );
    token
        .extra
        .jwt_claims
        .as_mut()
        .expect("the claims exist")
        .0
        .insert(
            String::from("sub"),
            JsonData::String(String::from("user-1")),
        );
    assert_eq!(
        resolve_request_principal(&request, &token).auth_method,
        AuthMethod::BearerJwt
    );
}

#[test]
fn token_principal_fallback() {
    let token = key(r#"{"api_key":"sk-test"}"#);
    let expected = token
        .view
        .token
        .token
        .as_ref()
        .expect("the key has a token")
        .expose_secret()
        .to_owned();
    let headers = HeaderMap::new();
    let request = principal_request(&headers, None);
    let principal = resolve_request_principal(&request, &token);
    assert_eq!(principal.subject, expected);
    assert_eq!(
        principal.credential_ref.token_id.as_deref(),
        Some(expected.as_str())
    );
    assert!(principal.credential_ref.key_id.is_none());
}

#[test]
fn optional_redis_backend() {
    let absent = RedisSource::new(None);
    assert!(absent.redis_cache().is_none());
    let backend = Arc::new(DummyRedis);
    let source = RedisSource::new(Some(Arc::clone(&backend)));
    let resolved = source
        .redis_cache()
        .expect("the injected backend comes back");
    assert!(Arc::ptr_eq(&resolved, &backend));
}

#[test]
fn destinations_resolve_filter_set() {
    let world = World::default();
    let token = key(PLAIN_KEY);
    seed_request_destinations(None, &token, None);
    assert!(world.events().is_empty(), "no injected port seeds nothing");
    assert!(safe_headers(None).is_empty());

    let mut headers = HeaderMap::new();
    headers.insert(HOST, HeaderValue::from_static("api.example.com"));
    seed_request_destinations(Some(&world), &token, Some(&headers));
    let seeded = world.seed_headers();
    assert_eq!(seeded.len(), 1);
    assert_eq!(
        seeded[0].get("host").map(String::as_str),
        Some("api.example.com")
    );
}

#[test]
fn disabled_callback_destination() {
    let world = World::default();
    let token = key(PLAIN_KEY);
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-litellm-disable-callbacks"),
        HeaderValue::from_static("true"),
    );
    seed_request_destinations(Some(&world), &token, Some(&headers));
    let seeded = world.seed_headers();
    assert_eq!(
        seeded[0]
            .get("x-litellm-disable-callbacks")
            .map(String::as_str),
        Some("true")
    );
}

#[test]
fn telemetry_failure_debug_only() {
    let (logs, _guard) = capture_logs();
    let world = World::default();
    world.fail_destinations();
    let token = key(PLAIN_KEY);
    seed_request_destinations(Some(&world), &token, None);
    let text = logs.text();
    assert!(text.contains(DESTINATION_RESOLUTION_FAILED), "{text}");
    assert!(text.contains("DEBUG"), "{text}");
    assert!(world.events().iter().any(|event| event == "seed"));
}
