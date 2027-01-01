use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::post;
use betterlite_auth::master_database_auth::ports::MasterKeyResolver;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::request_batch::lock;
use betterlite_server_mcp::lens_billing::completion::{
    BillingError, ChatRunner as _, InternalAuthorizer as _,
};
use betterlite_server_mcp::lens_billing::internal_request::CHAT_PATH;
use rstest::rstest;
use rust_decimal::Decimal;

use super::refusals::StoredKey;
use super::{ANALYSIS, COMPLETION, HASHED, analysis_request, identity};
use crate::app::edge::lens::billing::{Identities, JobAuthorizer};
use crate::app::edge::lens::chat::LoopbackChat;
use crate::auth::auth_identity::StageFailure;
use crate::routes::chat::call_hooks::inherited_privacy;
use crate::routes::tests::{empty_config, state_for};
use crate::state::ServerState;
use crate::virtual_key_auth::ports::InternalAdmission;

const ALLOWED_IPS: &str =
    "general_settings:\n  master_key: sk-lens-master\n  allowed_ips:\n    - 10.1.2.3\n";
const STAMPED: &str = r#"{"token":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","key_alias":"analysis-key","budget_reservation":{"reserved_cost":2.5,"entries":[],"finalized":false,"callback_bound":false,"input_cost":0}}"#;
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

// bind_budget_reservation_to_callbacks after an answer, unbind after a failure, so complete releases only a failed call's
#[rstest]
#[case::answered(StatusCode::OK, true)]
#[case::refused(StatusCode::TOO_MANY_REQUESTS, false)]
#[tokio::test]
async fn lens_loopback_chat_binds_the_reservation_only_to_an_answered_call(
    #[case] status: StatusCode,
    #[case] bound: bool,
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
    let mut authorized = identity("analysis-key");
    authorized.reservation = Some(reservation.clone());
    identities.park(&request, authorized);
    let answered = runner.run(&request, &ANALYSIS).await;
    assert_eq!(answered.is_ok(), bound, "{:?}", answered.err());
    assert_eq!(lock(&reservation.0).callback_bound, bound);
}

// the forced admission's answer, standing in for one that reserved budget and stamped the key
struct StampedAdmission(UserAPIKeyAuth);

#[async_trait]
impl InternalAdmission for StampedAdmission {
    async fn admit(
        &self,
        _auth: &mut UserAPIKeyAuth,
        _state: &Arc<ServerState>,
        _route: &str,
        _request_data: &JsonObject,
    ) -> Result<Option<UserAPIKeyAuth>, StageFailure> {
        Ok(Some(self.0.clone()))
    }
}

fn key(fields: &str) -> UserAPIKeyAuth {
    let dict: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(dict)).unwrap()
}

fn policy_server(admitted: &str) -> Arc<ServerState> {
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
    let admission: Arc<dyn InternalAdmission> = Arc::new(StampedAdmission(key(admitted)));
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
        server: policy_server(UNSTAMPED),
        identities: Arc::clone(&identities),
    };
    let mut request = analysis_request();
    request.client = Some((address.to_owned(), 4000_u16));
    let outcome = authorizer.authorize(HASHED, &request, &ANALYSIS).await;
    match refused {
        None => {
            outcome.unwrap();
            assert!(identities.take(&request).is_some());
        }
        Some(message) => {
            let error = outcome.unwrap_err();
            assert!(
                matches!(&error, BillingError::Proxy { status: 403, exception } if exception.message == message),
                "{error:?}"
            );
            assert!(identities.take(&request).is_none());
        }
    }
}

// request.state.budget_reservation: the handle the admission stamped goes on the request complete releases from
#[rstest]
#[case::stamped(STAMPED, Some(Decimal::new(25, 1)))]
#[case::unstamped(UNSTAMPED, None)]
#[tokio::test]
async fn lens_job_authorizer_hands_the_stamped_reservation_to_the_request(
    #[case] admitted: &str,
    #[case] reserved: Option<Decimal>,
) {
    let identities = Arc::new(Identities::default());
    let authorizer = JobAuthorizer {
        server: policy_server(admitted),
        identities: Arc::clone(&identities),
    };
    let request = analysis_request();
    authorizer
        .authorize(HASHED, &request, &ANALYSIS)
        .await
        .unwrap();
    let parked = identities.take(&request).unwrap();
    let held = parked.reservation.as_ref();
    assert_eq!(held.map(|handle| lock(&handle.0).reserved_cost), reserved);
    let cell = format!("{:?}", request.reservation);
    assert_eq!(
        cell.contains("reserved_cost: 2.5"),
        reserved.is_some(),
        "{cell}"
    );
}
