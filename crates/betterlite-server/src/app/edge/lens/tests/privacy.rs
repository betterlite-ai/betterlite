use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::extract::Extension;
use axum::http::StatusCode;
use axum::routing::post;
use betterlite_auth::agent_identity::error::POLICY_UNAVAILABLE_STATUS;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::{FailureHookCall, HookError};
use betterlite_config::loader::ConfigLoader;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensAnalysis;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::request_batch::lock;
use betterlite_server_mcp::lens_billing::completion::{ChatRunner as _, InternalAuthorizer as _};
use betterlite_server_mcp::lens_billing::internal_request::CHAT_PATH;
use rstest::rstest;

use super::ambient::{KEY_HASH, key};
use super::refusals::StoredKey;
use super::spend::register;
use super::{ANALYSIS, PEER, analysis_request, identity};
use crate::app::edge::lens::billing::{Identities, JobAuthorizer};
use crate::app::edge::lens::chat::LoopbackChat;
use crate::failure_hook::ports::LoggingFactory as _;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::failure_ports::factory::StateLoggingFactory;
use crate::proxy_logging::failure_ports::runtime::failure_runtime;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::state_for;
use crate::state::ServerState;
use crate::state::auth_errors::AuthFailureHook;

#[derive(Default)]
struct Failures(Mutex<Vec<(bool, String)>>);

#[async_trait]
impl CallbackLogger for Failures {
    fn callback_name(&self) -> &'static str {
        "lens_rejection_probe"
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let internal = LensAnalysis::default().is_lens_analysis();
        let messages = serde_json::to_string(&event.payload.messages).unwrap();
        lock(&self.0).push((internal, messages));
        Ok(())
    }
}

struct Rejection(StateLoggingFactory);

impl Rejection {
    async fn log(&self, data: &JsonMap) {
        let logging = self.0.create_logging(CHAT_PATH, "rejected", data).unwrap();
        let denied = ProxyHookError::Other("rejected".to_owned());
        logging.async_failure_handler(&denied, "").await;
    }
}

#[async_trait]
impl AuthFailureHook for Rejection {
    async fn transform(&self, call: FailureHookCall<'_>) -> Result<Option<AuthFailure>, HookError> {
        let data = call.request_data;
        let Some(Json::Object(metadata)) = data
            .get("litellm_metadata")
            .or_else(|| data.get("metadata"))
        else {
            panic!("the failure hook needs client metadata");
        };
        assert_eq!(
            metadata.get("requester_ip_address"),
            Some(&Json::Text(PEER.ip().to_string()))
        );
        let encoded = serde_json::to_string(data).unwrap();
        self.log(&serde_json::from_str(&encoded).unwrap()).await;
        Ok(None)
    }
}

fn rejected_server(probe: &Arc<Failures>) -> Arc<ServerState> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings:\n  master_key: sk-lens-master\nlitellm_settings:\n  turn_off_message_logging: false\n")
    .unwrap();
    let mut server = state_for(&config);
    let slot = Arc::get_mut(&mut server).unwrap();
    slot.auth_key_validation.has_database = true;
    slot.auth_admission.managed = None;
    let agent = key(&format!(r#"{{"token":"{KEY_HASH}","agent_id":"demo"}}"#));
    *lock(&slot.master_database_auth.resolver) = Some(Arc::new(StoredKey(Ok(agent))));
    register(slot, probe);
    let rejection = Rejection(StateLoggingFactory {
        runtime: Arc::new(failure_runtime(slot).unwrap()),
    });
    *lock(&slot.auth_errors.hook) = Some(Arc::new(rejection));
    server
}

async fn pre_call_denial(Extension(server): Extension<Arc<ServerState>>) -> StatusCode {
    let rejection = Rejection(StateLoggingFactory {
        runtime: Arc::new(failure_runtime(&server).unwrap()),
    });
    let data = serde_json::from_slice(&analysis_request().body).unwrap();
    rejection.log(&data).await;
    StatusCode::FORBIDDEN
}

#[rstest]
#[case::admission(true)]
#[case::pre_call(false)]
#[tokio::test]
async fn lens_rejected_calls_keep_worker_ip_privacy_and_analysis_scope(#[case] admission: bool) {
    let probe = Arc::new(Failures::default());
    let server = rejected_server(&probe);
    let request = analysis_request();
    lock(&request.privacy.0).message_logging_disabled = true;
    let identities = Arc::new(Identities::default());
    if admission {
        let authorizer = JobAuthorizer {
            server: Arc::clone(&server),
            identities,
        };
        let error = authorizer
            .authorize(KEY_HASH, &request, &ANALYSIS)
            .await
            .unwrap_err();
        assert_eq!(error.status(), POLICY_UNAVAILABLE_STATUS);
    } else {
        identities.park(&request, identity("analysis-key"));
        let runner = LoopbackChat {
            chat: Router::new().route(CHAT_PATH, post(pre_call_denial)),
            server: Arc::clone(&server),
            identities,
        };
        let Some(error) = runner.run(&request, &ANALYSIS).await.err() else {
            panic!("the pre-call policy should reject this request");
        };
        assert_eq!(error.status(), 403);
    }
    let status = pre_call_denial(Extension(Arc::clone(&server))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    drain_tasks(&server).await;
    let captured = lock(&probe.0);
    let [(true, private), (false, ordinary)] = captured.as_slice() else {
        panic!("expected an isolated Lens call and an ordinary request, got {captured:?}");
    };
    assert!(!private.contains("summarize the run"));
    assert!(ordinary.contains("summarize the run"), "{ordinary}");
}
