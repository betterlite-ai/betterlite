use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use super::Stores;
use crate::api::vector_search_routes::sdk::Pending;
use crate::routes::tests::empty_config;
use axum::http::StatusCode;
use betterlite_auth::auth_errors::request_state::ReceivedClock;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::vector_store_http_write::service::WriteTransport as _;
use chrono::{DateTime, Utc};
use rstest::rstest;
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
