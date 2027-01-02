use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::budget_counter::CounterEntityType;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::reservation_settlement::entry::ReservationEntry;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::lens_billing::completion::{
    BillingError, ChatRunner as _, InternalAuthorizer as _, OutboundError,
};
use betterlite_server_mcp::lens_billing::internal_request::CHAT_PATH;
use opentelemetry::Context;
use rstest::rstest;
use rust_decimal::Decimal;

use super::refusals::StoredKey;
use super::{ANALYSIS, COMPLETION, PEER, analysis_request, identity};
use crate::app::edge::lens::billing::{Identities, JobAuthorizer};
use crate::app::edge::lens::chat::LoopbackChat;
use crate::auth::auth_identity::StageFailure;
use crate::routes::chat::call_hooks::message_logging::inherited_privacy;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use crate::virtual_key_auth::ports::{InternalAdmission, PrincipalProjection, ProjectionError};

const ALLOWED_IPS: &str =
    "general_settings:\n  master_key: sk-lens-master\n  allowed_ips:\n    - 10.1.2.3\n";
pub(super) const STAMPED: &str = r#"{"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","key_alias":"analysis-key","budget_reservation":{"reserved_cost":2.5,"entries":[{"counter_key":"key:demo","entity_type":"key","entity_id":"demo"}],"finalized":false,"callback_bound":false,"input_cost":0}}"#;
// the analysis key id the worker row names, which the stored key carries as its token
pub(super) const KEY_HASH: &str =
    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const UNSTAMPED: &str = r#"{"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","key_alias":"analysis-key"}"#;

async fn inherited_chat(State(seen): State<Arc<Mutex<Option<bool>>>>) -> &'static str {
    *seen.lock().unwrap() = Some(inherited_privacy());
    COMPLETION
}

// inherit_message_logging_privacy(True) around the chat call: its hooks read the request's privacy from the context
#[rstest]
#[case::private(true)]
#[case::public(false)]
#[tokio::test]
async fn lens_loopback_chat_runs_the_chat_call_under_the_request_privacy(#[case] disabled: bool) {
    let seen: Arc<Mutex<Option<bool>>> = Arc::new(Mutex::new(None));
    let identities = Arc::new(Identities::default());
    let chat = Router::new()
        .route(CHAT_PATH, post(inherited_chat))
        .with_state(Arc::clone(&seen));
    let runner = LoopbackChat {
        chat,
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    identities.park(&request, identity("analysis-key"));
    *request.privacy.0.lock().unwrap() = PrivacyContext {
        message_logging_disabled: disabled,
    };
    runner.run(&request, &ANALYSIS).await.unwrap();
    assert_eq!(*seen.lock().unwrap(), Some(disabled));
    assert!(!inherited_privacy());
}

// A route that produces no spend callback must leave the hold for request cleanup.
#[rstest]
#[case::answered(StatusCode::OK, true)]
#[case::refused(StatusCode::TOO_MANY_REQUESTS, false)]
#[tokio::test]
async fn lens_http_success_alone_does_not_bind_a_reservation(
    #[case] status: StatusCode,
    #[case] success: bool,
) {
    let identities = Arc::new(Identities::default());
    let chat = Router::new().route(CHAT_PATH, post(move || async move { (status, COMPLETION) }));
    let runner = LoopbackChat {
        chat,
        server: state_for(&empty_config()),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    let reservation = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
    let mut pending = identity("analysis-key");
    pending.authorized.token = key(STAMPED);
    pending.authorized.reservation = Some(reservation.clone());
    identities.park(&request, pending);
    let answered = runner.run(&request, &ANALYSIS).await;
    assert_eq!(answered.is_ok(), success, "{:?}", answered.err());
    assert!(!lock(&reservation.0).callback_bound);
}

// the forced admission's answer, standing in for one that reserved budget and stamped the key; a recovered key comes back, an applied one replaces the caller's
struct StampedAdmission {
    key: UserAPIKeyAuth,
    recovered: bool,
}

#[async_trait]
impl InternalAdmission for StampedAdmission {
    async fn admit(
        &self,
        auth: &mut UserAPIKeyAuth,
        _state: &Arc<ServerState>,
        _route: &str,
        _request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        if request_identity(&mut self.key.clone())
            .reservation
            .is_some()
        {
            let entry = ReservationEntry {
                counter_key: Some("key:demo".to_owned()),
                entity_type: CounterEntityType::Key,
                entity_id: "demo".to_owned(),
                reserved_cost: None,
                applied_adjustment: Decimal::ZERO,
            };
            let hold = ReservationHandle::new(Decimal::new(25, 1), vec![entry], Decimal::ZERO);
            Context::map_current(|context| {
                context
                    .get::<ReservationSlot<ReservationHandle>>()
                    .unwrap()
                    .set(hold);
            });
        }
        if self.recovered {
            return Ok(Some(self.key.clone()));
        }
        *auth = self.key.clone();
        Ok(None)
    }
}

pub(super) fn key(fields: &str) -> UserAPIKeyAuth {
    let dict: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(dict)).unwrap()
}

pub(super) fn policy_server(admitted: &str, recovered: bool) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(ALLOWED_IPS)
    .unwrap();
    let mut server = state_for(&config);
    let slot = Arc::get_mut(&mut server).unwrap();
    slot.auth_key_validation.has_database = true;
    let resolver: Arc<dyn MasterKeyResolver> = Arc::new(StoredKey(Ok(key(UNSTAMPED))));
    *slot.master_database_auth.resolver.lock().unwrap() = Some(resolver);
    let admission: Arc<dyn InternalAdmission> = Arc::new(StampedAdmission {
        key: key(admitted),
        recovered,
    });
    slot.virtual_key_auth.internal_admission = Some(admission);
    server
}

// the internal Request carries the worker's client, so allowed_ips reads the address get_mcp_client_ip resolved
#[rstest]
#[case::listed("10.1.2.3", None)]
#[case::unlisted("10.9.9.9", Some("Access forbidden: IP address 10.9.9.9 not allowed."))]
#[tokio::test]
async fn lens_job_authorizer_checks_allowed_ips_against_the_worker_client(
    #[case] address: &str,
    #[case] refused: Option<&str>,
) {
    let identities = Arc::new(Identities::default());
    let authorizer = JobAuthorizer {
        server: policy_server(UNSTAMPED, false),
        identities: Arc::clone(&identities),
    };
    let mut request = analysis_request();
    request.client = Some((address.to_owned(), 4000_u16));
    let outcome = authorizer.authorize(KEY_HASH, &request, &ANALYSIS).await;
    match refused {
        None => {
            outcome.unwrap();
            assert!(identities.take(&request).is_some());
        }
        Some(message) => {
            let error = outcome.unwrap_err();
            assert!(
                matches!(&error, BillingError::Http { status: 403, detail } if detail == message),
                "{error:?}"
            );
            assert!(identities.take(&request).is_none());
        }
    }
}

// request.state.budget_reservation: the handle the admission stamped goes on the request complete releases from
#[rstest]
#[case::recovered_stamped(STAMPED, true, Some(Decimal::new(25, 1)))]
#[case::applied_stamped(STAMPED, false, Some(Decimal::new(25, 1)))]
#[case::applied_unstamped(UNSTAMPED, false, None)]
#[case::recovered_unstamped(UNSTAMPED, true, None)]
#[tokio::test]
async fn lens_job_authorizer_hands_the_stamped_reservation_to_the_request(
    #[case] admitted: &str,
    #[case] recovered: bool,
    #[case] reserved: Option<Decimal>,
) {
    let identities = Arc::new(Identities::default());
    let authorizer = JobAuthorizer {
        server: policy_server(admitted, recovered),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    authorizer
        .authorize(KEY_HASH, &request, &ANALYSIS)
        .await
        .unwrap();
    let parked = identities.take(&request).unwrap().authorized;
    // an applied key is projected with the worker's client as its peer; a recovered one is projected later by the runner
    let client = parked
        .principal
        .as_ref()
        .map(|context| context.principal.network.client_ip.clone());
    let expected = (!recovered).then(|| Some(PEER.ip().to_string()));
    assert_eq!(client, expected);
    let held = parked.reservation.as_ref();
    assert_eq!(held.map(|handle| lock(&handle.0).reserved_cost), reserved);
    let cell = format!("{:?}", request.reservation);
    assert_eq!(
        cell.contains("reserved_cost: 2.5"),
        reserved.is_some(),
        "{cell}"
    );
}

#[tokio::test]
async fn lens_bad_internal_uri_preserves_its_source() {
    let authorizer = JobAuthorizer {
        server: state_for(&empty_config()),
        identities: Arc::new(Identities::default()),
    };
    let mut request = analysis_request();
    request.scheme = "invalid scheme".to_owned();
    let error = authorizer
        .authorize(KEY_HASH, &request, &ANALYSIS)
        .await
        .unwrap_err();
    assert_eq!(error.status(), 500);
    assert!(matches!(
        error,
        BillingError::Outbound(OutboundError::Uri(_))
    ));
}

#[rstest]
#[case::name("bad name", "value")]
#[case::value("x-secret", "private\n")]
#[tokio::test]
async fn lens_bad_internal_headers_keep_their_kind_without_exposing_values(
    #[case] name: &str,
    #[case] value: &str,
) {
    let authorizer = JobAuthorizer {
        server: state_for(&empty_config()),
        identities: Arc::new(Identities::default()),
    };
    let mut request = analysis_request();
    request.headers.push((name.to_owned(), value.to_owned()));
    let failure = authorizer
        .authorize(KEY_HASH, &request, &ANALYSIS)
        .await
        .unwrap_err();
    assert_eq!(failure.status(), 500);
    assert!(failure.detail().contains(name));
    assert!(!failure.detail().contains("private"));
    let BillingError::Outbound(error) = failure else {
        panic!("expected an outbound construction failure");
    };
    match error {
        OutboundError::Name { .. } => assert_eq!(name, "bad name"),
        OutboundError::Value { .. } => assert_eq!(name, "x-secret"),
        OutboundError::Uri(_) => panic!("the URI is valid"),
    }
}

struct UnavailablePrincipal;

impl PrincipalProjection for UnavailablePrincipal {
    fn project(
        &self,
        _request: &PrincipalRequest<'_>,
        _auth: &UserAPIKeyAuth,
    ) -> Result<AuthContext, ProjectionError> {
        Err(ProjectionError)
    }
}

#[tokio::test]
async fn lens_recovered_key_reports_a_failed_principal_projection() {
    let identities = Arc::new(Identities::default());
    let mut server = policy_server(UNSTAMPED, true);
    Arc::get_mut(&mut server)
        .unwrap()
        .virtual_key_auth
        .principal = Arc::new(UnavailablePrincipal);
    let authorizer = JobAuthorizer {
        server: Arc::clone(&server),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    authorizer
        .authorize(KEY_HASH, &request, &ANALYSIS)
        .await
        .unwrap();
    let runner = LoopbackChat {
        chat: Router::new(),
        server,
        identities,
    };
    let Err(error) = runner.run(&request, &ANALYSIS).await else {
        panic!("expected the recovered key to fail projection");
    };
    assert_eq!(error.status(), 500);
    assert_eq!(
        error.detail(),
        "the request principal could not be projected"
    );
    assert!(matches!(error, BillingError::Principal));
}
