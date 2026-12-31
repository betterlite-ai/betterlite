use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Mutex};
use std::thread::{self, ThreadId};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::middleware::from_fn_with_state;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_server_passthrough::langfuse_passthrough::route::langfuse_router;
use futures_util::FutureExt as _;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::{Notify, Semaphore};
use tokio::task::yield_now;
use tokio::time::{advance, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::super::dependencies;
use super::super::super::intake::{Workers, run};
use super::super::{FixedResolver, PRIVATE_ADDRESS, loaded};
use super::{install_manager, sdk_request};
use crate::app::pass_through::ports::vertex::RelayAdapter;
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::routes::tests::state_in;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

fn mounted(
    ps: &PassThroughState,
    auth: Arc<Auth>,
    tasks: TaskTracker,
) -> (Router, Arc<AtomicUsize>) {
    let dns = Arc::new(AtomicUsize::new(0));
    let resolver = FixedResolver {
        address: PRIVATE_ADDRESS,
        calls: Arc::clone(&dns),
    };
    let workers = Workers {
        slots: Arc::new(Semaphore::new(1)),
        tasks,
    };
    let routes = langfuse_router(dependencies(ps, auth, resolver));
    (routes.route_layer(from_fn_with_state(workers, run)), dns)
}

struct Auth(&'static str);

#[async_trait]
impl VertexKeyAuth for Auth {
    async fn authenticate(
        &self,
        _api_key: &SecretString,
        _request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        let fields = serde_json::from_str(self.0).unwrap();
        Ok(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap())
    }
}

struct Forward {
    target: &'static str,
    host: Option<&'static str>,
}

#[async_trait]
impl PassThroughRoutes for Forward {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        assert_eq!(params.target, self.target);
        let host = params
            .custom_headers
            .get("host")
            .map(|value| value.to_str().unwrap());
        assert_eq!(host, self.host);
        let expected = if self.target == PROXY_TARGET {
            "Basic cGstZW52OnNrLWVudg=="
        } else {
            "Basic cGs6c2s="
        };
        assert_eq!(params.custom_headers["authorization"], expected);
        Ok(call.response)
    }
}

const TEAM: &str = r#"{"team_id":"blue"}"#;
const SETTINGS: &str = "
litellm_settings:
  default_team_settings:
    - team_id: blue
      callback_vars:
        langfuse_public_key: pk
        langfuse_secret_key: sk
        langfuse_host: https://langfuse.internal
";
const HOST_TARGET: &str = "https://langfuse.internal/api/public/projects";
const PROXY_TARGET: &str = "https://proxy.example/api/public/projects";

fn state(extra: &str, target: &'static str, host: Option<&'static str>) -> PassThroughState {
    let config = loaded(&format!("{SETTINGS}{extra}"));
    let environment = BTreeMap::from([
        (
            "LANGFUSE_HOST".to_owned(),
            "https://proxy.example".to_owned(),
        ),
        ("LANGFUSE_PUBLIC_KEY".to_owned(), "pk-env".to_owned()),
        ("LANGFUSE_SECRET_KEY".to_owned(), "sk-env".to_owned()),
    ]);
    let mut ps = PassThroughState::new(&state_in(&config, environment)).unwrap();
    ps.ports.relay = Arc::new(RelayAdapter {
        routes: Arc::new(Forward { target, host }),
    });
    ps
}

#[rstest]
#[case::private_default("", TEAM, StatusCode::BAD_REQUEST, HOST_TARGET, None)]
#[case::disabled(
    "  user_url_validation: false",
    TEAM,
    StatusCode::OK,
    HOST_TARGET,
    None
)]
#[case::verified(
    "  user_url_allowed_hosts: [langfuse.internal]",
    TEAM,
    StatusCode::OK,
    HOST_TARGET,
    Some("langfuse.internal")
)]
#[case::unverified(
    "  user_url_allowed_hosts: [langfuse.internal]\n  ssl_verify: false",
    TEAM,
    StatusCode::OK,
    "https://10.0.0.5/api/public/projects",
    Some("langfuse.internal")
)]
#[case::env("", "{}", StatusCode::OK, PROXY_TARGET, None)]
#[case::invalid_legacy(
    "",
    r#"{"team_metadata":{"callback_settings":{"callback_vars":{"unknown":"invalid"}}}}"#,
    StatusCode::BAD_REQUEST,
    PROXY_TARGET,
    None
)]
#[case::invalid_team_map(
    "    - team_id: red\n      callback_vars: []",
    r#"{"team_id":"red"}"#,
    StatusCode::BAD_REQUEST,
    PROXY_TARGET,
    None
)]
#[case::invalid_team_host(
    "    - team_id: red\n      callback_vars: {langfuse_host: 42}",
    r#"{"team_id":"red"}"#,
    StatusCode::BAD_REQUEST,
    PROXY_TARGET,
    None
)]
#[case::null_host(
    "    - team_id: red\n      callback_vars: {langfuse_host: null}",
    r#"{"team_id":"red"}"#,
    StatusCode::OK,
    PROXY_TARGET,
    None
)]
#[tokio::test]
async fn mounted_policy_controls_dynamic_hosts(
    #[case] extra: &str,
    #[case] principal: &'static str,
    #[case] status: StatusCode,
    #[case] target: &'static str,
    #[case] host: Option<&'static str>,
) {
    let ps = state(extra, target, host);
    let auth = Arc::new(Auth(principal));
    let (app, dns) = mounted(&ps, auth, TaskTracker::new());
    let reply = app.oneshot(sdk_request()).await.unwrap();
    assert_eq!(reply.status(), status);
    if host.is_some() {
        assert_eq!(dns.load(Ordering::SeqCst), 1);
    }
}

#[rstest]
#[case::typed(
    "turn_off_message_logging: true\n        langfuse_prompt_version: 42",
    StatusCode::OK
)]
#[case::sampling(
    "langsmith_sampling_rate: 0.3\n        arize_error_sampling_rate: 1\n        arize_success_sampling_rate: 0",
    StatusCode::OK
)]
#[case::disabled("litellm_disabled_callbacks: [s3, gcs]", StatusCode::OK)]
#[case::unknown("unexpected: 5", StatusCode::BAD_REQUEST)]
#[case::bad_version("langfuse_prompt_version: 0.5", StatusCode::BAD_REQUEST)]
#[case::bad_list("litellm_disabled_callbacks: [3]", StatusCode::BAD_REQUEST)]
#[case::bad_boolean("langfuse_environment: false", StatusCode::BAD_REQUEST)]
#[case::bad_object("langfuse_environment: {}", StatusCode::BAD_REQUEST)]
#[tokio::test]
async fn typed_team_variables_keep_credentials(#[case] fields: &str, #[case] status: StatusCode) {
    let extra = format!("        {fields}\n  user_url_validation: false");
    let ps = state(&extra, HOST_TARGET, None);
    let auth = Arc::new(Auth(TEAM));
    let (app, dns) = mounted(&ps, auth, TaskTracker::new());
    assert_eq!(app.oneshot(sdk_request()).await.unwrap().status(), status);
    assert_eq!(dns.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unknown_number_cannot_select_proxy_credentials() {
    let extra = "    - team_id: red\n      callback_vars: {unknown_number: 1}";
    let ps = state(extra, PROXY_TARGET, None);
    let auth = Arc::new(Auth(r#"{"team_id":"red"}"#));
    let (app, dns) = mounted(&ps, auth, TaskTracker::new());
    assert_eq!(
        app.oneshot(sdk_request()).await.unwrap().status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(dns.load(Ordering::SeqCst), 0);
}

struct CountCalls(Arc<AtomicUsize>);

#[async_trait]
impl PassThroughRoutes for CountCalls {
    async fn call_route(
        &self,
        _params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(call.response)
    }
}

struct SlowManager {
    runtime_thread: ThreadId,
    reads: AtomicUsize,
    started: Notify,
    resume: Mutex<Receiver<()>>,
}

impl SlowManager {
    async fn wait_until_stalled(&self) {
        timeout(Duration::from_secs(5), self.started.notified())
            .await
            .unwrap();
        yield_now().await;
    }
}

impl ManagerSecretReader for SlowManager {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            assert_ne!(thread::current().id(), self.runtime_thread);
            self.reads.fetch_add(1, Ordering::SeqCst);
            if matches!(secret_name, "LANGFUSE_PUBLIC_KEY" | "pk") {
                self.started.notify_one();
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
                return Some(SecretString::from("pk-env"));
            }
            Some(SecretString::from("sk-env"))
        })
    }
}

fn stall_public_key(
    ps: &mut PassThroughState,
    forwards: Arc<AtomicUsize>,
) -> (Arc<SlowManager>, SyncSender<()>) {
    ps.ports.relay = Arc::new(RelayAdapter {
        routes: Arc::new(CountCalls(forwards)),
    });
    let (release, resume) = sync_channel(1);
    let manager = Arc::new(SlowManager {
        runtime_thread: thread::current().id(),
        reads: AtomicUsize::new(0),
        started: Notify::new(),
        resume: Mutex::new(resume),
    });
    install_manager(&ps.secrets, Arc::<SlowManager>::clone(&manager));
    (manager, release)
}

async fn finish_worker(release: &SyncSender<()>, tasks: &TaskTracker) {
    release.send(()).unwrap();
    tasks.close();
    timeout(Duration::from_secs(5), tasks.wait()).await.unwrap();
}

enum Finish {
    Timeout,
    Disconnect,
    BeforePoll(u64),
}

const HOST_REFERENCE: &str = "    - team_id: red
      callback_vars:
        langfuse_public_key: pk
        langfuse_secret_key: sk
        langfuse_host: managed-host";

#[rstest]
#[case::timeout(Finish::Timeout, "{}")]
#[case::disconnect(Finish::Disconnect, "{}")]
#[case::at_deadline(Finish::BeforePoll(1), "{}")]
#[case::after_deadline(Finish::BeforePoll(2), "{}")]
#[case::team(Finish::Timeout, TEAM)]
#[case::unresolved_host(Finish::Timeout, r#"{"team_id":"red"}"#)]
#[case::team_disconnect(Finish::Disconnect, TEAM)]
#[case::team_deadline(Finish::BeforePoll(1), TEAM)]
#[tokio::test(start_paused = true)]
async fn timed_out_manager_keeps_its_slot_until_the_read_finishes(
    #[case] finish: Finish,
    #[case] principal: &'static str,
) {
    let mut ps = state(HOST_REFERENCE, PROXY_TARGET, None);
    let forwards = Arc::new(AtomicUsize::new(0));
    let (manager, release) = stall_public_key(&mut ps, Arc::clone(&forwards));
    let tasks = TaskTracker::new();
    let (app, dns) = mounted(&ps, Arc::new(Auth(principal)), tasks.clone());
    let mut pending = Box::pin(app.clone().oneshot(sdk_request()));
    assert!(pending.as_mut().now_or_never().is_none());
    manager.wait_until_stalled().await;
    advance(Duration::from_secs(3)).await;
    assert!(pending.as_mut().now_or_never().is_none());
    let late = match finish {
        Finish::Timeout => {
            advance(Duration::from_secs(2)).await;
            assert_eq!(pending.await.unwrap().status(), StatusCode::GATEWAY_TIMEOUT);
            None
        }
        Finish::Disconnect => {
            drop(pending);
            None
        }
        Finish::BeforePoll(seconds) => {
            advance(Duration::from_secs(seconds)).await;
            Some(pending)
        }
    };
    let busy = app.oneshot(sdk_request()).await.unwrap();
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    finish_worker(&release, &tasks).await;
    if let Some(response) = late {
        let status = response.await.unwrap().status();
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
    }
    assert_eq!(manager.reads.load(Ordering::SeqCst), 1);
    assert_eq!(dns.load(Ordering::SeqCst), 0);
    assert_eq!(forwards.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn closing_the_tracker_refuses_new_credential_reads() {
    let ps = state("", PROXY_TARGET, None);
    let tasks = TaskTracker::new();
    tasks.close();
    let (app, dns) = mounted(&ps, Arc::new(Auth("{}")), tasks);
    let reply = app.oneshot(sdk_request()).await.unwrap();
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(dns.load(Ordering::SeqCst), 0);
}
