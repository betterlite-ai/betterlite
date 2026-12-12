use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::Stores;
use crate::api::vector_search_routes::sdk::{InvokeError, Pending};
use crate::routes::tests::empty_config;
use axum::http::StatusCode;
use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::vector_store_http_write::service::WriteTransport as _;
use chrono::{DateTime, Utc};
use rstest::rstest;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::OnceCell;

use super::{RESULT, SEARCH, context, post, reply, routes, send, serve, state_for};
use crate::api::vector_file_routes::processing::ProcessorSettings;

#[tokio::test]
async fn team_public_priority() {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], RESULT),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "model_list:
  - model_name: backup
    litellm_params: {{model: openai/backup, api_base: 'http://{address}/backup', api_key: sk-backup, weight: 100}}
  - model_name: private-a
    model_info: {{team_id: a, team_public_model_name: primary}}
    litellm_params: {{model: openai/primary, api_base: 'http://{address}/primary', api_key: sk-primary}}
router_settings:
  routing_groups:
    - {{group_name: preferred, models: [backup, primary], routing_strategy: priority, model_priorities: {{primary: 1, backup: 2}}}}",
        address = server.address
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"model":"preferred","query":"hello"}"#);
    request
        .extensions_mut()
        .insert(context(r#"{"team_id":"a","user_role":"internal_user"}"#));
    send(&app, request, StatusCode::OK).await;
    let wire = server.finish().unwrap();
    assert!(wire.line.contains("/primary/vector_stores/"));
    assert!(wire.head.contains("sk-primary"));
    assert!(!wire.head.contains("sk-backup"));
}

struct Clock(DateTime<Utc>);

impl ReceivedClock for Clock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}

#[rstest]
#[case::before("2026-01-05T08:00:00.499Z", StatusCode::OK)]
#[case::after("2026-01-05T08:00:00.750Z", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn fractional_reservations(#[case] instant: &str, #[case] status: StatusCode) {
    let source = "model_list:
  - model_name: fractional
    litellm_params: {model: openai/embedding, mock_response: sample}
    model_info:
      access_windows:
        - {start: '09:00:00.500', end: '10:00', timezone: Europe/Berlin, team_ids: [owner]}";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.clock =
        Arc::new(Clock(instant.parse().unwrap()));
    let app = routes(&state, ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"fractional"}"#);
    request.extensions_mut().insert(context(
        r#"{"team_id":"other","user_role":"internal_user"}"#,
    ));
    let (_, body) = send(&app, request, status).await;
    if status == StatusCode::BAD_REQUEST {
        assert!(
            body.to_string()
                .contains("reserved for another team until 10:00 Europe/Berlin")
        );
    }
}

#[rstest]
#[case::authorized("allowed", StatusCode::OK)]
#[case::denied("other", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn fallback_grants(#[case] grant: &str, #[case] status: StatusCode) {
    let source = "general_settings:
  enforce_fallback_model_access: true
model_list:
  - model_name: reserved
    litellm_params: {model: openai/embedding, mock_response: sample}
    model_info:
      access_windows:
        - {start: '00:00', end: '12:00', timezone: UTC, team_ids: [owner]}
        - {start: '12:00', end: '00:00', timezone: UTC, team_ids: [owner]}
  - model_name: denied
    litellm_params: {model: openai/denied, api_base: 'http://127.0.0.1:1'}
  - model_name: allowed
    litellm_params: {model: openai/allowed, mock_response: sample}
router_settings:
  default_fallbacks: [denied, allowed]";
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(SEARCH, r#"{"query":"hello","model":"reserved"}"#);
    request.extensions_mut().insert(context(&format!(
        r#"{{"user_role":"internal_user","models":["reserved","{grant}"]}}"#
    )));
    let (_, body) = send(&app, request, status).await;
    if status == StatusCode::BAD_REQUEST {
        assert!(body.to_string().contains("reserved for another team"));
    }
}

#[rstest]
#[case::create(
    "/v1/vector_stores",
    r#"{"name":"docs","model":"busy"}"#,
    5,
    StatusCode::BAD_REQUEST
)]
#[case::disabled(
    SEARCH,
    r#"{"query":"hello","model":"busy"}"#,
    0,
    StatusCode::BAD_REQUEST
)]
#[case::search(SEARCH, r#"{"query":"hello","model":"busy"}"#, 1, StatusCode::OK)]
#[tokio::test]
async fn reservation_fallback_controls(
    #[case] path: &str,
    #[case] payload: &str,
    #[case] limit: i64,
    #[case] expected: StatusCode,
) {
    let source = format!(
        "model_list:
  - model_name: busy
    litellm_params: {{model: openai/embedding}}
    model_info:
      access_windows:
        - {{start: '00:00', end: '12:00', timezone: UTC, team_ids: [owner]}}
        - {{start: '12:00', end: '00:00', timezone: UTC, team_ids: [owner]}}
  - model_name: backup
    litellm_params: {{model: openai/backup, api_base: 'http://127.0.0.1:1'}}
router_settings:
  max_fallbacks: {limit}
  default_fallbacks: [{{model: backup, mock_response: sample}}]"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let app = routes(&state_for(&config), ProcessorSettings::default());
    let mut request = post(path, payload);
    request
        .extensions_mut()
        .insert(context(r#"{"user_role":"internal_user"}"#));
    let (_, body) = send(&app, request, expected).await;
    if expected == StatusCode::BAD_REQUEST {
        assert!(body.to_string().contains("reserved for another team"));
    }
}

#[tokio::test]
async fn pending_transport_timeout() {
    let state = state_for(&empty_config());
    let stores = Stores::new(&state, None).unwrap();
    let failure = OnceCell::new();
    let transport = Pending {
        server: &state,
        pool: &stores.clients,
        failure: &failure,
        studio_create: None,
        verify: None,
    };
    assert_eq!(
        transport.default_timeout(),
        state.shared.client.limits.read_timeout
    );
    assert!(!transport.default_timeout().is_zero());
}

const RESERVED: &str = "model_list:
  - model_name: reserved
    litellm_params: {model: openai/embedding, input_cost_per_token: 0, output_cost_per_token: 0}
    model_info:
      access_windows:
        - {start: '00:00', end: '12:00', timezone: UTC, team_ids: [owner]}
        - {start: '12:00', end: '00:00', timezone: UTC, team_ids: [owner]}
  - model_name: paid
    litellm_params: {model: openai/gpt-4o, mock_response: sample}";
const DEFAULT_CHAIN: &str = "router_settings:\n  default_fallbacks: [paid]";
const QUERY: &str = r#"{"query":"hello","model":"reserved"}"#;

async fn fallback_case(config: &str, key: &str, body: &str, status: StatusCode) {
    let config_file = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(config)
    .unwrap();
    let app = routes(&state_for(&config_file), ProcessorSettings::default());
    let mut request = post(SEARCH, body);
    request.extensions_mut().insert(context(key));
    let (_, result) = send(&app, request, status).await;
    if status == StatusCode::OK {
        assert_eq!(
            result.get("search_query").and_then(|value| value.as_str()),
            Some("sample query")
        );
    } else {
        assert!(
            result
                .to_string()
                .contains("Deployment reserved is reserved for another team")
        );
    }
}

#[rstest]
#[case::default("", StatusCode::BAD_REQUEST)]
#[case::off("general_settings: {enforce_fallback_budget: false}", StatusCode::OK)]
#[tokio::test]
async fn fallback_budget(#[case] settings: &str, #[case] status: StatusCode) {
    let config = format!("{RESERVED}\n{DEFAULT_CHAIN}\n{settings}");
    let key = r#"{"user_role":"internal_user","token":"hash","max_budget":10,"spend":10}"#;
    fallback_case(&config, key, QUERY, status).await;
}

#[tokio::test]
async fn team_public_fallback_grant() {
    let config = format!(
        "{RESERVED}
  - model_name: internal-backup
    litellm_params: {{model: openai/backup, mock_response: sample}}
    model_info: {{team_id: a, team_public_model_name: public-backup, access_groups: [gold]}}
general_settings:
  enforce_fallback_model_access: true
router_settings:
  default_fallbacks: [public-backup]"
    );
    fallback_case(
        &config,
        r#"{"user_role":"internal_user","team_id":"a","models":["reserved","gold"]}"#,
        QUERY,
        StatusCode::OK,
    )
    .await;
}

#[rstest]
#[case::disabled("true", QUERY, StatusCode::BAD_REQUEST)]
#[case::conflict(
    "true",
    r#"{"query":"hello","model":"reserved","disable_fallbacks":false}"#,
    StatusCode::BAD_REQUEST
)]
#[case::enabled(
    "false",
    r#"{"query":"hello","model":"reserved","disable_fallbacks":true}"#,
    StatusCode::OK
)]
#[case::ignore_string(r#""true""#, QUERY, StatusCode::OK)]
#[tokio::test]
async fn key_fallback_control(#[case] flag: &str, #[case] body: &str, #[case] status: StatusCode) {
    let key =
        format!(r#"{{"user_role":"internal_user","metadata":{{"disable_fallbacks":{flag}}}}}"#);
    fallback_case(&format!("{RESERVED}\n{DEFAULT_CHAIN}"), &key, body, status).await;
}

#[rstest]
#[case::zero(DEFAULT_CHAIN, r#""max_fallbacks":0"#, StatusCode::BAD_REQUEST)]
#[case::unresolved(DEFAULT_CHAIN, r#""fallbacks":["missing"]"#, StatusCode::BAD_REQUEST)]
#[case::parameters("", r#""fallbacks":[{"model":"paid","timeout":5}]"#, StatusCode::OK)]
#[case::empty(DEFAULT_CHAIN, r#""fallbacks":[]"#, StatusCode::BAD_REQUEST)]
#[case::replacement("", r#""fallbacks":["missing","paid"]"#, StatusCode::OK)]
#[case::group("", r#""fallbacks":[{"reserved":["paid"]}]"#, StatusCode::OK)]
#[case::max(
    "router_settings: {default_fallbacks: [paid], max_fallbacks: 0}",
    r#""max_fallbacks":1"#,
    StatusCode::OK
)]
#[tokio::test]
async fn request_fallback_controls(
    #[case] settings: &str,
    #[case] control: &str,
    #[case] status: StatusCode,
) {
    let body = format!(r#"{{"model":"reserved","query":"hello",{control}}}"#);
    fallback_case(&format!("{RESERVED}\n{settings}"), "{}", &body, status).await;
}

#[rstest]
#[case::sibling("[failed, paid]", StatusCode::OK)]
#[case::exhausted("[failed]", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn fallback_after_provider_error(#[case] targets: &str, #[case] status: StatusCode) {
    let response = reply(
        "503 Service Unavailable",
        &[("content-type", "application/json")],
        r#"{"error":{"message":"unavailable"}}"#,
    );
    let server = serve(response, Duration::ZERO).unwrap();
    let config = format!(
        "{RESERVED}
  - model_name: failed
    litellm_params: {{model: openai/failed, api_key: sk-failed, api_base: 'http://{}/v1'}}
router_settings:
  num_retries: 0
  default_fallbacks: {targets}",
        server.address
    );
    fallback_case(&config, "{}", QUERY, status).await;
    assert!(server.finish().unwrap().head.contains("sk-failed"));
}

#[rstest]
#[case::nested(2, StatusCode::OK)]
#[case::bounded(1, StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn nested_reservations(#[case] depth: i64, #[case] status: StatusCode) {
    let config = format!(
        "{RESERVED}
  - model_name: nested
    litellm_params: {{model: openai/nested}}
    model_info:
      access_windows:
        - {{start: '00:00', end: '12:00', timezone: UTC, team_ids: [other]}}
        - {{start: '12:00', end: '00:00', timezone: UTC, team_ids: [other]}}
router_settings:
  max_fallbacks: {depth}
  fallbacks: [{{reserved: [nested]}}, {{nested: [paid]}}]"
    );
    fallback_case(&config, "{}", QUERY, status).await;
}

struct AdvancingClock(AtomicBool);

impl ReceivedClock for AdvancingClock {
    fn now(&self) -> DateTime<Utc> {
        let instant = if self.0.swap(true, Ordering::SeqCst) {
            "2026-01-05T09:00:00.750Z"
        } else {
            "2026-01-05T09:00:00.499Z"
        };
        instant.parse().unwrap()
    }
}

#[tokio::test]
async fn backup_rechecks_clock() {
    let source = format!(
        "{RESERVED}
  - model_name: changing
    litellm_params: {{model: openai/changing, mock_response: sample}}
    model_info:
      access_windows:
        - {{start: '09:00:00.500', end: '10:00', timezone: UTC, team_ids: [other]}}
router_settings:
  default_fallbacks: [changing]"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let mut state = state_for(&config);
    Arc::get_mut(&mut state).unwrap().virtual_key_auth.clock =
        Arc::new(AdvancingClock(AtomicBool::new(false)));
    let app = routes(&state, ProcessorSettings::default());
    let mut request = post(SEARCH, QUERY);
    request.extensions_mut().insert(context("{}"));
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(
        body.to_string()
            .contains("Deployment reserved is reserved for another team")
    );
}

#[tokio::test]
async fn tls_initialization_deadline() {
    let state = state_for(&empty_config());
    let stores = Stores::new(&state, None).unwrap();
    let failure = OnceCell::new();
    let transport = Pending {
        server: &state,
        pool: &stores.clients,
        failure: &failure,
        studio_create: None,
        verify: Some(false),
    };
    let permits = stores.clients.slots.acquire_many(2).await.unwrap();
    assert!(matches!(
        transport.select(Duration::from_millis(10)).await,
        Err(InvokeError::Deadline(_))
    ));
    drop(permits);
    transport.select(Duration::from_secs(5)).await.unwrap();
    let held = stores.clients.slots.acquire_many(2).await.unwrap();
    transport.select(Duration::from_millis(10)).await.unwrap();
    let verified = Pending {
        verify: Some(true),
        ..transport
    };
    assert!(matches!(
        verified.select(Duration::from_millis(10)).await,
        Err(InvokeError::Deadline(_))
    ));
    drop(held);
}

#[tokio::test]
async fn fallback_destination_rejected() {
    let source = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(RESERVED)
    .unwrap();
    let app = routes(&state_for(&source), ProcessorSettings::default());
    let payload = r#"{"model":"reserved","query":"hello","fallbacks":[{"model":"paid","api_base":"https://example.invalid"}]}"#;
    let mut request = post(SEARCH, payload);
    request.extensions_mut().insert(context("{}"));
    let (_, body) = send(&app, request, StatusCode::BAD_REQUEST).await;
    assert!(
        body.to_string()
            .contains("api_base cannot be set in a search fallback")
    );
}
