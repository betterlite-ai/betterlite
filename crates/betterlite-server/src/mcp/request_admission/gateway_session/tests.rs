#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use betterlite_auth::admitted_key::key_identity;
use betterlite_auth::admitted_user::ReadFault;
use betterlite_auth::auth_errors::conversion::AuthFailure as WrappedAuthFailure;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::mcp_bearer_credentials::Settings as SigningConfig;
use betterlite_config::sections::mcp_bearer_credentials::defect::SigningConfigDefect;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Notify;
use tokio::time::error::Elapsed;
use tokio::time::timeout;

use crate::mcp::live_admission::live_gates::mapping::GateRejection;
use crate::mcp::live_admission::{
    AdmissionGates, AdmissionRejection, AdmissionRequest, GateFailure,
};
use crate::mcp::request_admission::RequestAdmissionError;
use crate::mcp::request_admission::derived_keys::{DerivedKeyError, DerivedKeys, Slot};
use crate::mcp::request_admission::gateway_session::GatewaySessionArm as _;
use crate::mcp::request_admission::tests::{
    ArmFixture, GateScript, MASTER_KEY, challenge_of, harness, recorded, session_bearer,
    www_authenticate,
};

#[rstest]
#[case(None)]
#[case(Some(""))]
#[tokio::test]
async fn session_missing_master_key_is_500(#[case] master_key: Option<&str>) {
    let mut harness = harness(&[]);
    harness.master_key = master_key.map(|key| SecretString::from(key.to_owned()));
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, "Bearer llm_session_x"),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        error,
        RequestAdmissionError::Http { status: 500, .. }
    ));
    assert!(recorded(&harness.calls).is_empty());
}

#[tokio::test]
async fn session_pre_db_gate_runs_before_the_signing_keys() {
    let mut harness = harness(&[]);
    harness.gates.pre_db = GateScript::Rejected;
    harness.signing = SigningConfig::Invalid(SigningConfigDefect::Malformed);
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, "Bearer llm_session_x"),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, RequestAdmissionError::Live(_)));
    assert_eq!(recorded(&harness.calls), vec!["pre_db"]);
}

#[tokio::test]
async fn session_invalid_signing_config_is_500() {
    let mut harness = harness(&[]);
    harness.signing = SigningConfig::Invalid(SigningConfigDefect::Malformed);
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, "Bearer llm_session_x"),
    )
    .await
    .unwrap_err();
    match error {
        RequestAdmissionError::Http { status, detail } => {
            assert_eq!(status, 500);
            assert_eq!(
                detail,
                JsonValue::String(String::from(
                    "Server misconfigured: mcp_session_token_signing is invalid"
                ))
            );
        }
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Reload(_)
        | RequestAdmissionError::Challenge(_)
        | RequestAdmissionError::Anonymous(_)) => {
            panic!("expected the signing 500, got {other:?}")
        }
    }
}

#[rstest]
#[case("Bearer llm_session_garbage")]
#[case("Bearer sk-test")]
#[tokio::test]
async fn session_invalid_bearer_challenges(#[case] authorization: &str) {
    let harness = harness(&[]);
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, authorization),
    )
    .await
    .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(www_authenticate(&challenge).contains("invalid_token"));
}

#[tokio::test]
async fn session_admits_the_live_user() {
    let harness = harness(&[]);
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let auth = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, &authorization),
    )
    .await
    .unwrap();
    assert_eq!(key_identity(&auth).user_id, Some("test-user"));
    assert_eq!(
        recorded(&harness.calls),
        vec!["pre_db", "user:test-user:false", "route", "common"]
    );
}

#[tokio::test]
async fn session_reload_401_challenges() {
    let mut harness = harness(&[]);
    harness.users.fault = Some(ReadFault::Refused);
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, &authorization),
    )
    .await
    .unwrap_err();
    assert_eq!(challenge_of(error).status, 401);
    assert_eq!(
        recorded(&harness.calls),
        vec!["pre_db", "user:test-user:false"]
    );
}

#[tokio::test]
async fn session_reload_503_passes_through() {
    let mut harness = harness(&[]);
    harness.users.fault = Some(ReadFault::DatabaseUnavailable {
        message: String::from("database down"),
    });
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, &authorization),
    )
    .await
    .unwrap_err();
    match error {
        RequestAdmissionError::Reload(failure) => assert_eq!(failure.status(), 503),
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Http { .. }
        | RequestAdmissionError::Challenge(_)
        | RequestAdmissionError::Anonymous(_)) => {
            panic!("expected the reload 503, got {other:?}")
        }
    }
}

#[tokio::test]
async fn session_live_policy_401_challenges() {
    let mut harness = harness(&[]);
    harness.gates.route = GateScript::Unclassified;
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, &authorization),
    )
    .await
    .unwrap_err();
    let challenge = challenge_of(error);
    assert_eq!(challenge.status, 401);
    assert!(www_authenticate(&challenge).contains("invalid_token"));
}

#[tokio::test]
async fn session_live_policy_503_passes_through() {
    let mut harness = harness(&[]);
    harness.gates.common = GateScript::Outage;
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, &authorization),
    )
    .await
    .unwrap_err();
    match error {
        RequestAdmissionError::Live(AdmissionRejection::Http { status, .. }) => {
            assert_eq!(status, 503);
        }
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Reload(_)
        | RequestAdmissionError::Http { .. }
        | RequestAdmissionError::Challenge(_)
        | RequestAdmissionError::Anonymous(_)) => {
            panic!("expected the live 503, got {other:?}")
        }
    }
}

#[tokio::test]
async fn session_budget_failure_passes_through() {
    let mut harness = harness(&[]);
    harness.gates.route = GateScript::Budget;
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    let error = Box::pin(
        harness
            .admission()
            .admit_gateway_session(&ctx, &authorization),
    )
    .await
    .unwrap_err();
    match error {
        RequestAdmissionError::Live(AdmissionRejection::Http { status, .. }) => {
            assert_eq!(status, 429);
        }
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Reload(_)
        | RequestAdmissionError::Http { .. }
        | RequestAdmissionError::Challenge(_)
        | RequestAdmissionError::Anonymous(_)) => {
            panic!("expected the budget status, got {other:?}")
        }
    }
}

// How the live gates wrap a credential they refused
#[derive(Clone, Copy)]
enum WrappedFailure {
    Http(u16),
    Proxy(&'static str),
}

struct WrappedGates {
    failure: WrappedFailure,
}

impl WrappedGates {
    fn rejected(&self) -> GateRejection {
        let failure = match self.failure {
            WrappedFailure::Http(status_code) => WrappedAuthFailure::Http {
                detail: String::from("credential rejected"),
                param: None,
                status_code,
                invalid_virtual_key: false,
            },
            WrappedFailure::Proxy(code) => WrappedAuthFailure::Proxy {
                exception: ProxyException::new(ProxyExceptionInit {
                    message: String::from("credential rejected"),
                    error_type: String::from("proxy_exception"),
                    param: None,
                    code: ExceptionCode::Text(code.to_owned()),
                    headers: BTreeMap::new(),
                    openai_code: None,
                    provider_specific_fields: BTreeMap::new(),
                }),
                invalid_virtual_key: false,
            },
        };
        GateRejection::Auth(Box::new(failure))
    }
}

impl AdmissionGates for WrappedGates {
    type Rejection = GateRejection;

    fn pre_db_read_checks(
        &self,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<GateRejection>>> + Send {
        ready(Ok(()))
    }

    fn route_allowed(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> Result<(), GateFailure<GateRejection>> {
        Err(GateFailure::Rejected(self.rejected()))
    }

    fn common_checks(
        &self,
        _key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = Result<(), GateFailure<GateRejection>>> + Send {
        ready(Ok(()))
    }
}

async fn wrapped_session_error(
    failure: WrappedFailure,
) -> RequestAdmissionError<io::Error, GateRejection> {
    let harness = harness(&[]);
    let admission = harness.admission_with(WrappedGates { failure });
    let authorization = session_bearer();
    let fixture = ArmFixture::empty();
    let ctx = fixture.context(&harness.registry, "/mcp");
    Box::pin(admission.admit_gateway_session(&ctx, &authorization))
        .await
        .unwrap_err()
}

#[tokio::test]
async fn session_wrapped_gate_401_challenges() {
    let error = wrapped_session_error(WrappedFailure::Http(401)).await;
    match error {
        RequestAdmissionError::Challenge(challenge) => {
            assert_eq!(challenge.status, 401);
            assert!(www_authenticate(&challenge).contains("invalid_token"));
        }
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Reload(_)
        | RequestAdmissionError::Http { .. }
        | RequestAdmissionError::Anonymous(_)) => {
            panic!("expected the wrapped 401 challenge, got {other:?}")
        }
    }
}

#[tokio::test]
async fn session_wrapped_proxy_401_passes_through() {
    let error = wrapped_session_error(WrappedFailure::Proxy("401")).await;
    match error {
        RequestAdmissionError::Live(AdmissionRejection::Gate(GateRejection::Auth(failure))) => {
            match *failure {
                WrappedAuthFailure::Proxy { exception, .. } => {
                    assert_eq!(exception.code, "401");
                    assert_eq!(exception.message, "credential rejected");
                }
                other @ (WrappedAuthFailure::BudgetExceeded { .. }
                | WrappedAuthFailure::ModelAccessDenied { .. }
                | WrappedAuthFailure::Http { .. }
                | WrappedAuthFailure::Database(_)
                | WrappedAuthFailure::Other { .. }) => {
                    panic!("expected the proxy failure, got {other:?}")
                }
            }
        }
        other @ (RequestAdmissionError::Headers(_)
        | RequestAdmissionError::Auth(_)
        | RequestAdmissionError::Live(_)
        | RequestAdmissionError::Reload(_)
        | RequestAdmissionError::Http { .. }
        | RequestAdmissionError::Challenge(_)
        | RequestAdmissionError::Anonymous(_)) => {
            panic!("expected the wrapped proxy rejection, got {other:?}")
        }
    }
}

#[tokio::test]
async fn session_wrapped_gate_403_passes_through() {
    let error = wrapped_session_error(WrappedFailure::Http(403)).await;
    assert!(matches!(
        error,
        RequestAdmissionError::Live(AdmissionRejection::Gate(_))
    ));
}

#[tokio::test]
async fn session_wrapped_proxy_403_passes_through() {
    let error = wrapped_session_error(WrappedFailure::Proxy("403")).await;
    assert!(matches!(
        error,
        RequestAdmissionError::Live(AdmissionRejection::Gate(_))
    ));
}

#[tokio::test]
async fn session_keys_are_cached_per_master_key() {
    let harness = harness(&[]);
    let admission = harness.admission();
    let key = SecretString::from(MASTER_KEY.to_owned());
    let first = admission
        .derived_keys
        .session(&key, &SigningConfig::Absent)
        .await
        .unwrap();
    let second = admission
        .derived_keys
        .session(&key, &SigningConfig::Absent)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    let other = SecretString::from(String::from("another-master-key-long-enough"));
    let third = admission
        .derived_keys
        .session(&other, &SigningConfig::Absent)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &third));
}

fn secret(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

const RELEASE_TIMEOUT: Duration = Duration::from_secs(30);

// A blocking KDF gate: the job marks itself started, then waits until the test releases it
#[derive(Default)]
struct DerivationGate {
    started: Notify,
    released: AtomicBool,
    signal: Condvar,
    guard: Mutex<()>,
}

impl DerivationGate {
    // Runs inside the blocking job, never on the test's runtime thread
    fn block_until_released(&self) {
        self.started.notify_one();
        let deadline = Instant::now().checked_add(RELEASE_TIMEOUT);
        let mut guard = self.guard.lock().unwrap_or_else(PoisonError::into_inner);
        while !self.released.load(Ordering::SeqCst) {
            let Some(end) = deadline else {
                return;
            };
            let Some(remaining) = end.checked_duration_since(Instant::now()) else {
                return;
            };
            let (next, _timeout) = self
                .signal
                .wait_timeout(guard, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            guard = next;
        }
    }

    fn release(&self) {
        let guard = self.guard.lock().unwrap_or_else(PoisonError::into_inner);
        self.released.store(true, Ordering::SeqCst);
        self.signal.notify_all();
        drop(guard);
    }
}

// Releases the KDF on assertion failures, so a failed test cannot leave the blocking job stuck
struct GateRelease {
    gate: Arc<DerivationGate>,
}

impl Drop for GateRelease {
    fn drop(&mut self) {
        self.gate.release();
    }
}

#[tokio::test]
async fn session_concurrent_derivations_share_one_kdf() {
    let slot: Slot<u32> = Slot::default();
    let launched = Arc::new(AtomicUsize::new(0));
    let key = secret("concurrent-master-key");
    let first = slot.derived(
        &key,
        {
            let first_count = Arc::clone(&launched);
            move |_key| {
                first_count.fetch_add(1, Ordering::SeqCst);
                Ok(1_u32)
            }
        },
        true,
    );
    let second = slot.derived(
        &key,
        {
            let second_count = Arc::clone(&launched);
            move |_key| {
                second_count.fetch_add(1, Ordering::SeqCst);
                Ok(2_u32)
            }
        },
        true,
    );
    let outcomes = tokio::join!(first, second);
    let shared = outcomes.0.unwrap();
    let repeated = outcomes.1.unwrap();
    assert!(Arc::ptr_eq(&shared, &repeated));
    assert_eq!(launched.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn session_cancelled_derivation_still_fills_the_cache() {
    let slot: Slot<u32> = Slot::default();
    let launched = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(DerivationGate::default());
    let _release = GateRelease {
        gate: Arc::clone(&gate),
    };
    let key = secret("cancelled-master-key");
    let mut pending = Box::pin(slot.derived(
        &key,
        {
            let job_gate = Arc::clone(&gate);
            let first_count = Arc::clone(&launched);
            move |_key| {
                job_gate.block_until_released();
                first_count.fetch_add(1, Ordering::SeqCst);
                Ok(9_u32)
            }
        },
        true,
    ));
    let still_running = timeout(Duration::from_millis(20), pending.as_mut()).await;
    assert!(matches!(still_running, Err(Elapsed { .. })));
    timeout(Duration::from_secs(5), gate.started.notified())
        .await
        .expect("the derivation job must start");
    drop(pending);
    gate.release();
    let reused = slot
        .derived(
            &key,
            {
                let second_count = Arc::clone(&launched);
                move |_key| {
                    second_count.fetch_add(1, Ordering::SeqCst);
                    Ok(11_u32)
                }
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(*reused, 9_u32);
    assert_eq!(launched.load(Ordering::SeqCst), 1_usize);
}

#[tokio::test]
async fn session_shutdown_awaits_a_cancelled_derivation() {
    let slot: Slot<u32> = Slot::default();
    let gate = Arc::new(DerivationGate::default());
    let _release = GateRelease {
        gate: Arc::clone(&gate),
    };
    let key = secret("shutdown-master-key");
    let mut pending = Box::pin(slot.derived(
        &key,
        {
            let job_gate = Arc::clone(&gate);
            move |_key| {
                job_gate.block_until_released();
                Ok(7_u32)
            }
        },
        true,
    ));
    let still_running = timeout(Duration::from_millis(20), pending.as_mut()).await;
    assert!(matches!(still_running, Err(Elapsed { .. })));
    timeout(Duration::from_secs(5), gate.started.notified())
        .await
        .expect("the derivation job must start");
    drop(pending);
    let mut shutdown = Box::pin(slot.shutdown());
    let closed_too_early = timeout(Duration::from_millis(20), shutdown.as_mut()).await;
    assert!(matches!(closed_too_early, Err(Elapsed { .. })));
    gate.release();
    timeout(Duration::from_secs(5), shutdown)
        .await
        .expect("shutdown awaits the derivation its cancelled request left behind");
}

#[tokio::test]
async fn session_derivations_after_shutdown_are_refused() {
    let keys = DerivedKeys::default();
    keys.shutdown().await;
    let master_key = secret(MASTER_KEY);
    let envelope = keys.envelope(&master_key).await.unwrap_err();
    assert!(matches!(envelope, DerivedKeyError::Shutdown));
    let session = keys
        .session(&master_key, &SigningConfig::Absent)
        .await
        .unwrap_err();
    assert!(matches!(session, DerivedKeyError::Shutdown));
    let configured = keys
        .session(
            &master_key,
            &SigningConfig::Invalid(SigningConfigDefect::Malformed),
        )
        .await
        .unwrap_err();
    assert!(matches!(configured, DerivedKeyError::Shutdown));
}

#[tokio::test]
async fn session_failed_derivation_is_not_cached() {
    let slot: Slot<u32> = Slot::default();
    let key = secret("failed-master-key");
    let failure = slot
        .derived(&key, move |_key| Err(DerivedKeyError::Lost), true)
        .await
        .unwrap_err();
    assert!(matches!(failure, DerivedKeyError::Lost));
    let derived = slot
        .derived(&key, move |_key| Ok(5_u32), true)
        .await
        .unwrap();
    assert_eq!(*derived, 5_u32);
}

#[tokio::test]
async fn session_panicking_derivation_is_reported() {
    let slot: Slot<u32> = Slot::default();
    let key = secret("panicking-master-key");
    let failure = slot
        .derived(
            &key,
            |_key| -> Result<u32, DerivedKeyError> { panic!("the KDF panicked") },
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(failure, DerivedKeyError::Panicked));
    let derived = slot.derived(&key, |_key| Ok(5_u32), true).await.unwrap();
    assert_eq!(*derived, 5_u32);
}

#[tokio::test]
async fn session_cache_is_keyed_by_the_exact_master_key() {
    let slot: Slot<u32> = Slot::default();
    let key = secret("alpha-master-key");
    let first = slot.derived(&key, |_key| Ok(1_u32), true).await.unwrap();
    let repeated = slot.derived(&key, |_key| Ok(2_u32), true).await.unwrap();
    assert!(Arc::ptr_eq(&first, &repeated));
    let same_length = slot
        .derived(&secret("alpha-master-kez"), |_key| Ok(3_u32), true)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &same_length));
    let other_length = slot
        .derived(&secret("alpha-master-key-longer"), |_key| Ok(4_u32), true)
        .await
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &other_length));
}
