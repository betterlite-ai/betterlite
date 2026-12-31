#![cfg(test)]

mod deps {
    include!("tests/deps.rs");

    mod lifetimes {
        use std::convert::Infallible;
        use std::fs::read_to_string;
        use std::future::{pending, poll_fn};
        use std::pin::Pin;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Mutex, Weak};
        use std::time::Duration;

        use async_trait::async_trait;
        use axum::body::Body;
        use axum::http::{Extensions, Request, Response};
        use betterlite_auth::reservation_settlement::error::SettlementError;
        use betterlite_auth::reservation_settlement::handle::ReservationHandle;
        use betterlite_logging::passthrough_stream_lifecycle::ports::{
            StreamJobKind, StreamLoggingJob, StreamLoggingQueue as _,
        };
        use betterlite_logging::worker::{
            Admission, DEFAULT_MAX_QUEUE_SIZE, DEFAULT_TIMEOUT_SUMMARY_WINDOW, LoggingWorker,
            Rejection, WorkerSettings,
        };
        use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
        use betterlite_server_base::middleware::budget_release::{
            BudgetReleaseLayer, ReservationReleaser,
        };
        use http_body::Body as _;
        use indexmap::IndexMap;
        use rstest::rstest;
        use rust_decimal::Decimal;
        use tempfile::NamedTempFile;
        use tokio::time::{sleep, timeout};
        use tokio_util::task::TaskTracker;
        use tower::{Layer as _, ServiceExt as _, service_fn};
        use tracing::subscriber::set_default;

        use super::server_state;
        use crate::app::pass_through::routes::deps::PassThroughState;
        use crate::app::pass_through::routes::deps::runtime::{
            shared_runtime, stop_on_close, worker_settings,
        };
        use crate::budget_services::BudgetReleaser;
        use crate::passthrough_runtime::tests::base;
        use crate::passthrough_runtime::{PassThroughRuntime, RuntimeInputs};

        #[derive(Default)]
        struct Releases(AtomicUsize);

        #[async_trait]
        impl ReservationReleaser for Releases {
            type Reservation = ReservationHandle;
            type Error = SettlementError;

            async fn release(
                &self,
                _reservation: &ReservationHandle,
            ) -> Result<(), SettlementError> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        fn job(ran: &Arc<AtomicBool>) -> StreamLoggingJob {
            let flag = Arc::clone(ran);
            StreamLoggingJob {
                kind: StreamJobKind::Success,
                work: Box::pin(async move { flag.store(true, Ordering::SeqCst) }),
            }
        }

        fn bound(handle: &ReservationHandle) -> bool {
            let held = handle.0.lock().unwrap();
            held.callback_bound
        }

        fn unbind(handle: &ReservationHandle) {
            handle.0.lock().unwrap().callback_bound = false;
        }

        // Background::drain waits for this tracker with no cap before the outbound drain and pipeline.stop
        #[tokio::test]
        async fn the_runtime_worker_drains_when_the_background_tracker_closes() {
            let state = server_state();
            let runtime = shared_runtime(&state).unwrap();
            let ran = Arc::new(AtomicBool::new(false));
            let queue = &runtime.streaming.queue;
            assert!(matches!(queue.submit(job(&ran)), Admission::Accepted));
            state.shared.shutdown.start_shutdown();
            let tracker = state.shared.audit.tasks.lock().unwrap().clone();
            tracker.close();
            timeout(Duration::from_secs(5), tracker.wait())
                .await
                .unwrap();
            assert!(ran.load(Ordering::SeqCst));
            assert!(!state.shared.http.tracker.is_closed());
            let late = queue.submit(job(&Arc::new(AtomicBool::new(false))));
            assert!(matches!(late, Admission::Rejected(Rejection::Closed)));
        }

        // a kept worker waits for the close, a losing build's stops at once, and one whose server is gone stops then
        #[tokio::test(start_paused = true)]
        async fn a_kept_worker_waits_for_the_close_or_the_end_of_its_server() {
            let tracker = TaskTracker::new();
            let runtime = || Arc::new(PassThroughRuntime::new(base()));
            let (kept, lost, orphan) = (runtime(), runtime(), runtime());
            let (owner, leaving) = (Arc::new(()), Arc::new(()));
            stop_on_close(&tracker, Arc::clone(&kept), Arc::downgrade(&owner));
            stop_on_close(&tracker, Arc::clone(&lost), Weak::<()>::new());
            stop_on_close(&tracker, Arc::clone(&orphan), Arc::downgrade(&leaving));
            sleep(Duration::from_secs(1)).await;
            let ran = Arc::new(AtomicBool::new(false));
            assert!(matches!(kept.worker.submit(job(&ran)), Admission::Accepted));
            assert!(matches!(
                orphan.worker.submit(job(&ran)),
                Admission::Accepted
            ));
            let refused = lost.worker.submit(job(&ran));
            assert!(matches!(refused, Admission::Rejected(Rejection::Closed)));
            drop(leaving);
            sleep(Duration::from_secs(1)).await;
            let ended = orphan.worker.submit(job(&ran));
            assert!(matches!(ended, Admission::Rejected(Rejection::Closed)));
            assert!(matches!(kept.worker.submit(job(&ran)), Admission::Accepted));
            tracker.close();
            timeout(Duration::from_secs(5), tracker.wait())
                .await
                .unwrap();
            let closed = kept.worker.submit(job(&ran));
            assert!(matches!(closed, Admission::Rejected(Rejection::Closed)));
        }

        fn hanging(_ran: &Arc<AtomicBool>) -> StreamLoggingJob {
            StreamLoggingJob {
                kind: StreamJobKind::Success,
                work: Box::pin(pending()),
            }
        }

        fn six_seconds(ran: &Arc<AtomicBool>) -> StreamLoggingJob {
            let flag = Arc::clone(ran);
            StreamLoggingJob {
                kind: StreamJobKind::Success,
                work: Box::pin(async move {
                    sleep(Duration::from_secs(6)).await;
                    flag.store(true, Ordering::SeqCst);
                }),
            }
        }

        // a 10 s MAX_TIME_TO_CLEAR_QUEUE window finishes a 6 s callback and cuts off one that never ends
        #[rstest]
        #[case::drained(job, false)]
        #[case::slow(six_seconds, false)]
        #[case::cut_off(hanging, true)]
        #[tokio::test(start_paused = true)]
        async fn a_worker_stopped_before_its_queue_drains_warns(
            #[case] work: fn(&Arc<AtomicBool>) -> StreamLoggingJob,
            #[case] warned: bool,
        ) {
            let log = NamedTempFile::new().unwrap();
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_writer(Arc::new(log.reopen().unwrap()))
                .finish();
            let guard = set_default(subscriber);
            let settings = WorkerSettings {
                max_queue_size: DEFAULT_MAX_QUEUE_SIZE,
                concurrency: 1,
                event_timeout: Duration::from_secs(30),
                shutdown_drain: Duration::from_secs(10),
                timeout_summary_window: DEFAULT_TIMEOUT_SUMMARY_WINDOW,
            };
            let stopping = Arc::new(PassThroughRuntime::new(RuntimeInputs {
                worker: Arc::new(LoggingWorker::start(settings).unwrap()),
                ..base()
            }));
            let ran = Arc::new(AtomicBool::new(false));
            assert!(matches!(
                stopping.worker.submit(work(&ran)),
                Admission::Accepted
            ));
            sleep(Duration::from_millis(10)).await;
            let tracker = TaskTracker::new();
            stop_on_close(&tracker, stopping, Weak::<()>::new());
            tracker.close();
            timeout(Duration::from_secs(20), tracker.wait())
                .await
                .unwrap();
            drop(guard);
            let written = read_to_string(log.path()).unwrap();
            assert_eq!(
                written.contains("stopped before their queues drained"),
                warned
            );
            assert_eq!(ran.load(Ordering::SeqCst), !warned);
        }

        #[rstest]
        #[case::unset(None, Some(Duration::from_secs(5)))]
        #[case::empty(Some(""), Some(Duration::from_secs(5)))]
        #[case::seconds(Some(" 2.5 "), Some(Duration::from_millis(2500)))]
        #[case::negative(Some("-1"), Some(Duration::ZERO))]
        #[case::unbounded(Some("inf"), Some(Duration::MAX))]
        #[case::not_a_number(Some("soon"), None)]
        fn drain_follows_clear_queue(#[case] text: Option<&str>, #[case] drain: Option<Duration>) {
            let set = text.map(|value| ("MAX_TIME_TO_CLEAR_QUEUE".to_owned(), value.to_owned()));
            let environment = set.into_iter().collect();
            let built = worker_settings(WorkerSettings::default(), &environment);
            assert_eq!(built.ok().map(|settings| settings.shutdown_drain), drain);
        }

        #[tokio::test]
        async fn bound_routes_take_the_reservation_key_auth_stamped() {
            let state = server_state();
            let built = PassThroughState::new(&state).unwrap();
            let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
            let slot = ReservationSlot(Arc::new(Mutex::new(Some(handle.clone()))));
            let mut extensions = Extensions::new();
            extensions.insert(slot.clone());
            let (routes, held) = built.routes.bound(&extensions).unwrap();
            assert!(slot.0.lock().unwrap().is_none());
            let mut params = IndexMap::new();
            routes.handler.deps.binder.bind(&mut params);
            assert!(bound(&handle));
            unbind(&handle);
            routes.handler.deps.streaming.binder.bind(&mut params);
            assert!(bound(&handle));
            unbind(&handle);
            drop(held);
            let (empty, nothing) = built.routes.bound(&Extensions::new()).unwrap();
            empty.handler.deps.binder.bind(&mut params);
            assert!(!bound(&handle));
            assert!(nothing.handle.is_none());
        }

        // the release layer finds the slot empty, so only the dropped body releases it, and its exact size stays for gzip
        #[tokio::test]
        async fn a_reply_keeps_its_reservation_past_the_release_layer() {
            let state = server_state();
            let built = Arc::new(PassThroughState::new(&state).unwrap());
            let releases = Arc::new(Releases::default());
            let counted = Arc::clone(&releases);
            let routes = Arc::clone(&built.routes);
            let reply = service_fn(move |request: Request<Body>| {
                let handle = ReservationHandle::new(Decimal::ONE, Vec::new(), Decimal::ZERO);
                let slot = request
                    .extensions()
                    .get::<ReservationSlot<ReservationHandle>>();
                slot.unwrap().set(handle);
                let (_routes, mut held) = routes.bound(request.extensions()).unwrap();
                let recorded: Arc<BudgetReleaser> = Arc::<Releases>::clone(&counted);
                held.releaser = recorded;
                let body = Response::new(Body::from("chunk"));
                async move { Ok::<_, Infallible>(held.attach(body)) }
            });
            let layer = BudgetReleaseLayer {
                releaser: Arc::clone(&releases),
                tasks: TaskTracker::new(),
            };
            let request = Request::new(Body::empty());
            let response = layer.layer(reply).oneshot(request).await;
            let mut streamed = response.unwrap().into_body();
            assert_eq!(releases.0.load(Ordering::SeqCst), 0);
            let hint = (streamed.size_hint().exact(), streamed.is_end_stream());
            assert_eq!(hint, (Some(5), false));
            let frame = poll_fn(|cx| Pin::new(&mut streamed).poll_frame(cx)).await;
            assert_eq!(frame.unwrap().unwrap().into_data().unwrap(), "chunk");
            assert!(streamed.is_end_stream());
            drop(streamed);
            let tracker = &state.shared.http.tracker;
            tracker.close();
            timeout(Duration::from_secs(5), tracker.wait())
                .await
                .unwrap();
            assert_eq!(releases.0.load(Ordering::SeqCst), 1);
        }
    }

    mod shared {
        use std::sync::Arc;

        use axum::http::Extensions;
        use betterlite_models::price_lookup::PriceLookup as _;

        use super::server_state;
        use crate::app::pass_through::routes::deps::PassThroughState;
        use crate::app::pass_through::routes::deps::runtime::ServicePrices;

        const PRICED: &str = "gpt-4o";

        #[tokio::test]
        async fn mount_and_mount_public_share_one_runtime() {
            let state = server_state();
            let mounted = PassThroughState::new(&state).unwrap();
            let public = PassThroughState::new(&state).unwrap();
            let (first, _first_held) = mounted.routes.bound(&Extensions::new()).unwrap();
            let (second, _second_held) = public.routes.bound(&Extensions::new()).unwrap();
            let stored = state.shared.pass_through_logging.get().unwrap();
            assert!(Arc::ptr_eq(
                &first.handler.deps.worker,
                &second.handler.deps.worker
            ));
            assert!(Arc::ptr_eq(
                &first.handler.deps.worker,
                &stored.streaming.queue
            ));
        }

        #[tokio::test]
        async fn every_family_reads_the_process_registries() {
            let state = server_state();
            let built = PassThroughState::new(&state).unwrap();
            let registries = &state.shared.config_sync.pass_through;
            assert!(Arc::ptr_eq(&built.registries, registries));
            assert!(Arc::ptr_eq(
                &built.ports.credentials.router,
                &registries.credentials
            ));
            assert!(Arc::ptr_eq(&built.routes.server, &state));
            assert!(Arc::ptr_eq(
                &built.ports.settings,
                &state.shared.general_settings
            ));
            assert!(Arc::ptr_eq(&built.model_cost, &state.shared.model_cost));
            assert!(Arc::ptr_eq(&built.secrets, &state.shared.secrets));
        }

        #[tokio::test]
        async fn prices_answer_what_the_cost_service_lookup_answers() {
            let state = server_state();
            let service = state.cost_service.service.as_ref().unwrap();
            let prices = ServicePrices(Arc::clone(service));
            let lookup = &service.lookup;
            let resolved = prices.effective_model_info(PRICED, None).unwrap();
            let expected_info = lookup.effective_model_info(PRICED, None).unwrap();
            assert!(!resolved.is_empty());
            assert!(resolved.keys().eq(expected_info.keys()));
            let raw = prices.raw_cost_map_entry(PRICED).unwrap();
            let expected_raw = lookup.raw_cost_map_entry(PRICED).unwrap();
            assert!(!raw.is_empty());
            assert!(raw.keys().eq(expected_raw.keys()));
            let priced = prices.effective_priced_model(PRICED, None).unwrap();
            let expected_priced = lookup.effective_priced_model(PRICED, None).unwrap();
            assert!(!priced.record.is_empty());
            assert!(priced.record.keys().eq(expected_priced.record.keys()));
        }
    }

    mod targets {
        use std::collections::BTreeMap;

        use axum::http::{HeaderMap, Method, Uri};
        use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
        use betterlite_openai::openai_base_config::Object as JsonMap;

        use super::server_state;
        use crate::app::pass_through::routes::deps::adapters::UrlTargets;
        use crate::passthrough_route_factory::ports::{
            AdapterCall, AdapterRoute, Adapters as _, CompletionRuntime as _, CustomHeaderCall,
            EnrichCall, RequestView,
        };

        #[test]
        fn targets_resolve_no_adapter_and_recognize_no_model() {
            assert!(
                UrlTargets
                    .resolve("custom_callbacks.handler", None)
                    .is_none()
            );
            assert!(!UrlTargets.is_recognized_model("gpt-4o"));
            assert!(UrlTargets.router().is_none());
        }

        #[tokio::test]
        async fn every_adapter_call_answers_an_internal_error() {
            let state = server_state();
            let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
            let (method, uri, headers) =
                (Method::POST, Uri::from_static("/adapter"), HeaderMap::new());
            let (data, general_settings) = (JsonMap::new(), JsonMap::new());
            let enrich = EnrichCall {
                data: JsonMap::new(),
                request: RequestView {
                    method: &method,
                    uri: &uri,
                    headers: &headers,
                },
                key: &caller,
                general_settings: &general_settings,
                version: None,
                proxy_config: &state.shared.proxy_config,
            };
            let completion = AdapterCall {
                route: AdapterRoute::Direct,
                data: &data,
            };
            let refusals = [
                UrlTargets.add_litellm_data(enrich).await.unwrap_err(),
                UrlTargets
                    .pre_call_hook(&caller, JsonMap::new(), "pass_through_endpoint")
                    .await
                    .unwrap_err(),
                UrlTargets.adapter_completion(completion).await.unwrap_err(),
            ];
            let kinds: Vec<&str> = refusals
                .iter()
                .map(|refusal| refusal.error_type.as_str())
                .collect();
            assert_eq!(kinds, ["internal_server_error"; 3]);
        }

        #[test]
        fn adapter_headers_answer_an_internal_error() {
            let caller = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
            let header_call = CustomHeaderCall {
                key: &caller,
                model_id: None,
                cache_key: None,
                api_base: None,
                version: None,
                response_cost: None,
            };
            let error = UrlTargets.custom_headers(header_call).unwrap_err();
            assert_eq!(error.error_type, "internal_server_error");
        }
    }

    mod failures {
        use std::io;
        use std::sync::Arc;

        use betterlite_logging::passthrough_stream_lifecycle::failure::{
            StreamFailure, StreamFailureDispatch as _,
        };
        use betterlite_models::decisions::Json;
        use futures_util::FutureExt as _;
        use tokio::time::timeout;

        use super::{Duration, created, server_state};
        use crate::app::pass_through::routes::deps::failure::StreamFailures;
        use crate::passthrough::callbacks::TeamCallbackWiring;
        use crate::proxy_logging::failure_ports::runtime::failure_runtime;

        #[tokio::test]
        async fn a_stream_failure_runs_the_async_failure_handlers_on_the_stream_state() {
            let state = server_state();
            let failures = StreamFailures {
                runtime: Arc::new(failure_runtime(&state).unwrap()),
            };
            let logging = created(&TeamCallbackWiring::default());
            let failure = StreamFailure::upstream(
                "APIConnectionError".to_owned(),
                "the upstream closed the stream".to_owned(),
                String::new(),
                Arc::new(io::Error::other("the upstream closed the stream")),
            );
            failures
                .dispatch_failure(Arc::clone(&logging.object), &failure)
                .await;
            let logged = logging
                .object
                .read(&mut |held| {
                    held.model_call_details
                        .get("has_logged_async_failure")
                        .cloned()
                })
                .unwrap();
            assert_eq!(logged, Some(Json::Bool(true)));
        }

        // the caller of the failure work goes away after its first poll; the blocking handlers still put the state back
        #[tokio::test]
        async fn a_cancelled_failure_dispatch_still_restores_the_stream_state() {
            let state = server_state();
            let failures = StreamFailures {
                runtime: Arc::new(failure_runtime(&state).unwrap()),
            };
            let logging = created(&TeamCallbackWiring::default());
            let failure = StreamFailure::upstream(
                "APIConnectionError".to_owned(),
                "cancelled".to_owned(),
                String::new(),
                Arc::new(io::Error::other("cancelled")),
            );
            let work = failures.dispatch_failure(Arc::clone(&logging.object), &failure);
            drop(work.now_or_never());
            let tracker = &state.shared.http.tracker;
            tracker.close();
            timeout(Duration::from_secs(5), tracker.wait())
                .await
                .unwrap();
            assert!(logging.object.slot.lock().unwrap().is_some());
        }
    }

    mod settings {
        use std::path::PathBuf;

        use betterlite_db::budget_permission_rows::JsonData;
        use rstest::rstest;

        use super::server_state;
        use crate::app::pass_through::routes::deps::config::{
            FileEndpoints, NoTeams, file_endpoints,
        };
        use crate::app::pass_through::routes::deps::writes::Writer;
        use crate::endpoints::passthrough_config_reads::caller::CallerAccess;
        use crate::endpoints::passthrough_config_reads::ports::{
            ConfigEndpointsSource as _, GeneralSettingsReader as _, SettingsReadError,
            TeamLookup as _,
        };
        use crate::proxy_config_state::state::ProxyConfigState;

        const DECLARED: &str = r#"[{"path": "/declared", "target": "http://declared.test"}]"#;

        fn snapshot_with(general_settings: &str) -> ProxyConfigState {
            let mut config = ProxyConfigState::new(PathBuf::from("config.yaml"), false);
            let text = format!(r#"{{"general_settings": {general_settings}}}"#);
            config.replace_snapshot(&serde_json::from_str(&text).unwrap());
            config
        }

        #[rstest]
        #[case::limited_caller(CallerAccess::Limited, SettingsReadError::NotAllowed)]
        #[case::admin_without_a_database(CallerAccess::FullAdmin, SettingsReadError::Unavailable)]
        #[case::viewer_without_a_database(CallerAccess::AdminView, SettingsReadError::Unavailable)]
        #[tokio::test]
        async fn settings_refuse_a_limited_caller_and_a_missing_database(
            #[case] access: CallerAccess,
            #[case] expected: SettingsReadError,
        ) {
            let state = server_state();
            let reader = Writer::new(state);
            let read = reader
                .general_setting("pass_through_endpoints", access)
                .await;
            assert_eq!(read, Err(expected));
        }

        #[test]
        fn file_endpoints_read_the_resolved_general_settings_list() {
            let config = snapshot_with(&format!(r#"{{"pass_through_endpoints": {DECLARED}}}"#));
            let expected: Vec<JsonData> = serde_json::from_str(DECLARED).unwrap();
            assert_eq!(file_endpoints(&config), expected);
        }

        #[rstest]
        #[case::no_general_settings_key("{}")]
        #[case::null_list(r#"{"pass_through_endpoints": null}"#)]
        #[case::not_a_list(r#"{"pass_through_endpoints": "/declared"}"#)]
        fn file_endpoints_list_none_without_a_declared_list(#[case] general_settings: &str) {
            assert!(file_endpoints(&snapshot_with(general_settings)).is_empty());
        }

        #[test]
        fn file_endpoints_list_none_without_general_settings() {
            let config = ProxyConfigState::new(PathBuf::from("config.yaml"), false);
            assert!(file_endpoints(&config).is_empty());
        }

        #[test]
        fn the_file_source_hands_back_its_entries() {
            let entries: Vec<JsonData> = serde_json::from_str(DECLARED).unwrap();
            let source = FileEndpoints {
                entries: entries.clone(),
            };
            assert_eq!(source.configured_endpoints(), Some(entries.as_slice()));
        }

        #[tokio::test]
        async fn no_team_is_ever_found() {
            assert_eq!(NoTeams.find_team_metadata("team-a").await.unwrap(), None);
        }
    }

    mod writes {
        include!("deps/tests/writes.rs");
    }

    mod held_socket {
        include!("deps/tests/held_socket.rs");
    }
}

mod sockets;

mod registration {
    use std::collections::BTreeMap;
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::Router;
    use axum::body::{Body, Bytes, to_bytes};
    use axum::extract::State;
    use axum::http::{Request, StatusCode, header};
    use axum::routing::get;
    use betterlite_config::loader::ConfigLoader;
    use futures_util::StreamExt as _;
    use futures_util::stream::{iter, pending};
    use rstest::rstest;
    use serde::Deserialize;
    use tokio::time::{sleep, timeout};
    use tower::ServiceExt as _;

    use crate::app::pass_through::routes::deps::PassThroughState;
    use crate::app::pass_through::{bound_fallback, mount, mount_public};
    use crate::passthrough::route_registration::{
        PassThroughEndpoint, initialize_pass_through_endpoints,
    };
    use crate::routes::tests::{router, state_for};
    use crate::server::listener::{ListenerOptions, Listening, TlsFiles};
    use crate::state::ServerState;

    const MASTER_KEY: &str = "sk-pass-through-master";
    const MASTER: &str = "general_settings:\n  master_key: sk-pass-through-master\n";
    const POST_ONLY: &str = r#"{"path": "/registration-post-only", "target": "http://127.0.0.1:9/post-only", "methods": ["POST"]}"#;
    const PROJECT_RELAY: &str = r#"{"path": "/project/registration-relay", "target": "http://127.0.0.1:9/relay", "methods": ["POST"]}"#;

    #[derive(Deserialize)]
    struct Detail {
        detail: String,
    }

    struct Reply {
        status: StatusCode,
        allow: Option<String>,
        body: Vec<u8>,
    }

    fn server() -> Arc<ServerState> {
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(MASTER)
        .unwrap();
        state_for(&config)
    }

    fn booted(state: &Arc<ServerState>) -> Router {
        router(Arc::clone(state), Router::new(), Router::new())
    }

    async fn call(app: Router, method: &str, path: &str, key: Option<&str>) -> Reply {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(secret) = key {
            request = request.header(header::AUTHORIZATION, format!("Bearer {secret}"));
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let allow = response
            .headers()
            .get(header::ALLOW)
            .map(|value| value.to_str().unwrap().to_owned());
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        Reply {
            status,
            allow,
            body: body.to_vec(),
        }
    }

    fn detail(reply: &Reply) -> String {
        serde_json::from_slice::<Detail>(&reply.body)
            .unwrap()
            .detail
    }

    #[rstest]
    #[case::list("GET", "/config/pass_through_endpoint")]
    #[case::team_list("GET", "/config/pass_through_endpoint/team/team-a")]
    #[case::create("POST", "/config/pass_through_endpoint")]
    #[case::update("POST", "/config/pass_through_endpoint/endpoint-a")]
    #[case::delete("DELETE", "/config/pass_through_endpoint?endpoint_id=endpoint-a")]
    #[tokio::test]
    async fn config_routes_answer_inside_the_key_auth(#[case] method: &str, #[case] path: &str) {
        let reply = call(booted(&server()), method, path, None).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_config_read_needs_a_database() {
        let path = "/config/pass_through_endpoint";
        let reply = call(booted(&server()), "GET", path, Some(MASTER_KEY)).await;
        assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    }

    // the inner write router reads its body under max_request_size_mb, not axum's 2 MiB default
    #[tokio::test]
    async fn a_config_write_above_two_mib_passes_a_larger_configured_limit() {
        let config = ConfigLoader {
            lookup: BTreeMap::<String, String>::new(),
        }
        .load(&format!("{MASTER}  max_request_size_mb: 4\n"))
        .unwrap();
        let padding = "a".repeat(3 * 1_048_576);
        let endpoint = format!(
            r#"{{"path": "/registration-large", "target": "http://127.0.0.1:9/large", "headers": {{"pad": "{padding}"}}}}"#
        );
        let request = Request::post("/config/pass_through_endpoint")
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(endpoint))
            .unwrap();
        let response = booted(&state_for(&config)).oneshot(request).await.unwrap();
        assert_ne!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[rstest]
    #[case::without_a_key(None)]
    #[case::with_the_master_key(Some(MASTER_KEY))]
    #[tokio::test]
    async fn an_unknown_path_answers_not_found(#[case] key: Option<&str>) {
        let reply = call(booted(&server()), "GET", "/registration-no-such-route", key).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(detail(&reply), "Not Found");
    }

    fn install(state: &ServerState, endpoint_json: &str) {
        let endpoint: PassThroughEndpoint = serde_json::from_str(endpoint_json).unwrap();
        let shared = &state.shared;
        initialize_pass_through_endpoints(
            &shared.config_sync.pass_through.routes,
            &[endpoint],
            None,
            &shared.secrets,
            &shared.environment,
        )
        .unwrap();
    }

    #[tokio::test]
    async fn failed_listener_setup_leaves_no_stream_worker() {
        let state = server();
        let tracker = state.shared.audit.tasks.lock().unwrap().clone();
        let initial = tracker.len();
        let app = bare(&state);
        let options = ListenerOptions {
            keep_alive_seconds: 5,
            limit_concurrency: None,
            max_requests: None,
            tls: Some(TlsFiles {
                certfile: PathBuf::new(),
                keyfile: PathBuf::new(),
            }),
        };
        let result = Listening::prepare(&options, Arc::clone(&state.shared.in_flight)).await;
        assert!(result.is_err());
        drop(app);
        assert!(state.shared.pass_through_logging.get().is_none());
        assert_eq!(tracker.len(), initial);
    }

    #[rstest]
    #[case::miss(None, StatusCode::NOT_FOUND, None)]
    #[case::wrong_method(Some("GET"), StatusCode::METHOD_NOT_ALLOWED, Some("GET, HEAD"))]
    #[case::invalid_allow(Some("GET\n"), StatusCode::METHOD_NOT_ALLOWED, None)]
    #[tokio::test(start_paused = true)]
    async fn a_late_install_cannot_take_a_stalled_body_after_a_miss(
        #[case] initial: Option<&str>,
        #[case] status: StatusCode,
        #[case] allow: Option<&str>,
    ) {
        let state = server();
        let path = "/registration-post-only";
        if let Some(method) = initial {
            let verbs = serde_json::to_string(&[method]).unwrap();
            let endpoint = format!(
                r#"{{"path":"{path}","target":"http://127.0.0.1:9/old","methods":{verbs}}}"#
            );
            install(&state, &endpoint);
        }
        let ps = PassThroughState::new(&state).unwrap();
        let body = Body::from_stream(pending::<Result<Bytes, io::Error>>());
        let request = Request::post(path).body(body).unwrap();
        let dispatch = bound_fallback(State(Arc::new(ps)), request);
        install(&state, POST_ONLY);
        let reply = timeout(Duration::from_secs(1), dispatch).await.unwrap();
        assert_eq!(reply.status(), status);
        let methods = reply.headers().get(header::ALLOW);
        assert_eq!(methods.map(|value| value.to_str().unwrap()), allow);
        let bytes = to_bytes(reply.into_body(), 1024).await.unwrap();
        let answer: Detail = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(Some(answer.detail.as_str()), status.canonical_reason());
        assert!(state.shared.pass_through_logging.get().is_none());
        assert_eq!(
            stalled(bare(&state), path).await,
            StatusCode::REQUEST_TIMEOUT
        );
    }

    async fn stalled(app: Router, path: &str) -> StatusCode {
        let body = Body::from_stream(pending::<Result<Bytes, io::Error>>());
        let request = Request::post(path)
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .body(body)
            .unwrap();
        let answered = timeout(Duration::from_secs(120), app.oneshot(request));
        answered.await.unwrap().unwrap().status()
    }

    // Starlette's router answers before user_api_key_auth runs, so the key makes no difference
    #[rstest]
    #[case::without_a_key(None)]
    #[case::with_the_master_key(Some(MASTER_KEY))]
    #[tokio::test]
    async fn a_configured_endpoint_refuses_other_methods(#[case] key: Option<&str>) {
        let state = server();
        install(&state, POST_ONLY);
        let path = "/registration-post-only";
        let reply = call(booted(&state), "GET", path, key).await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.allow.as_deref(), Some("POST"));
    }

    #[tokio::test]
    async fn a_configured_project_endpoint_passes_the_gate() {
        let state = server();
        install(&state, PROJECT_RELAY);
        let path = "/project/registration-relay";
        let reply = call(booted(&state), "POST", path, Some(MASTER_KEY)).await;
        assert_ne!(reply.status, StatusCode::NOT_FOUND);
        // the target port is closed, so only the configured relay's own failure answers here
        assert_ne!(reply.status, StatusCode::OK);
        let absent = call(
            booted(&state),
            "POST",
            "/project/registration-absent",
            Some(MASTER_KEY),
        )
        .await;
        assert_eq!(absent.status, StatusCode::NOT_FOUND);
        assert_eq!(detail(&absent), "Not Found");
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_config_write_answers_request_timeout() {
        let status = stalled(booted(&server()), "/config/pass_through_endpoint").await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
    }

    // each chunk lands inside the idle bound, so the upload runs past the config routes' 30 second deadline
    #[tokio::test(start_paused = true)]
    async fn a_slow_configured_upload_outlives_the_config_deadline() {
        let state = server();
        install(&state, POST_ONLY);
        let chunks = iter([" ", " ", " ", "{}"]).then(|chunk| async move {
            sleep(Duration::from_secs(20)).await;
            Ok::<Bytes, io::Error>(Bytes::from_static(chunk.as_bytes()))
        });
        let request = Request::post("/registration-post-only")
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .body(Body::from_stream(chunks))
            .unwrap();
        let answered = timeout(Duration::from_secs(300), booted(&state).oneshot(request));
        let status = answered.await.unwrap().unwrap().status();
        assert_ne!(status, StatusCode::REQUEST_TIMEOUT);
    }

    // the fallback reads only a body the table serves, and key auth before it has a deadline
    #[rstest]
    #[case::configured(booted, "/registration-post-only", StatusCode::REQUEST_TIMEOUT)]
    #[case::bare_configured(bare, "/registration-post-only", StatusCode::REQUEST_TIMEOUT)]
    #[case::unmapped(bare, "/registration-missing", StatusCode::NOT_FOUND)]
    #[case::admitted(booted, "/openai/registration-missing", StatusCode::REQUEST_TIMEOUT)]
    #[tokio::test(start_paused = true)]
    async fn a_stalled_body_answers_by_what_the_table_serves(
        #[case] app: fn(&Arc<ServerState>) -> Router,
        #[case] path: &str,
        #[case] answer: StatusCode,
    ) {
        let state = server();
        install(&state, POST_ONLY);
        assert_eq!(stalled(app(&state), path).await, answer);
    }

    fn bare(state: &Arc<ServerState>) -> Router {
        mount(Router::new(), state)
    }

    #[tokio::test]
    async fn a_recognized_route_still_passes_the_gate() {
        let reply = call(booted(&server()), "GET", "/v1/models", Some(MASTER_KEY)).await;
        assert_ne!(reply.status, StatusCode::NOT_FOUND);
    }

    #[rstest]
    #[case::keyed(mount)]
    #[case::public(mount_public)]
    #[tokio::test]
    async fn the_mounts_keep_the_routes_they_are_given(
        #[case] mounted: fn(Router, &Arc<ServerState>) -> Router,
    ) {
        let given = Router::new().route("/registration-kept", get(|| async { "kept" }));
        let app = mounted(given, &server());
        let reply = call(app, "GET", "/registration-kept", None).await;
        assert_eq!(reply.status, StatusCode::OK);
        assert_eq!(reply.body, b"kept");
    }
}
