#![cfg(test)]

mod deps {
    include!("tests/deps.rs");

    mod shared {
        use std::sync::Arc;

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
            let stored = state.shared.pass_through_logging.get().unwrap();
            assert!(Arc::ptr_eq(&mounted.runtime, &public.runtime));
            assert!(Arc::ptr_eq(&mounted.runtime, stored));
            assert!(Arc::ptr_eq(
                &mounted.handler.deps.completion,
                &public.runtime.completion
            ));
            assert!(Arc::ptr_eq(
                &mounted.handler.deps.streaming.queue,
                &public.handler.deps.streaming.queue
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
            assert!(Arc::ptr_eq(&built.handler, &built.routes.handler));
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
            let resolved = prices.effective_model_info(PRICED, None).unwrap();
            let raw = prices.raw_cost_map_entry(PRICED).unwrap();
            let priced = prices.effective_priced_model(PRICED, None).unwrap();
            let lookup = &service.lookup;
            assert!(!resolved.is_empty());
            assert_eq!(
                resolved.keys().collect::<Vec<_>>(),
                lookup
                    .effective_model_info(PRICED, None)
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>()
            );
            assert!(!raw.is_empty());
            assert_eq!(
                raw.keys().collect::<Vec<_>>(),
                lookup
                    .raw_cost_map_entry(PRICED)
                    .unwrap()
                    .keys()
                    .collect::<Vec<_>>()
            );
            assert!(!priced.record.is_empty());
            assert_eq!(
                priced.record.keys().collect::<Vec<_>>(),
                lookup
                    .effective_priced_model(PRICED, None)
                    .unwrap()
                    .record
                    .keys()
                    .collect::<Vec<_>>()
            );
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
            let header_call = CustomHeaderCall {
                key: &caller,
                model_id: None,
                cache_key: None,
                api_base: None,
                version: None,
                response_cost: None,
            };
            let refusals = [
                UrlTargets.add_litellm_data(enrich).await.unwrap_err(),
                UrlTargets
                    .pre_call_hook(&caller, JsonMap::new(), "pass_through_endpoint")
                    .await
                    .unwrap_err(),
                UrlTargets.adapter_completion(completion).await.unwrap_err(),
                UrlTargets.custom_headers(header_call).unwrap_err(),
            ];
            let kinds: Vec<&str> = refusals
                .iter()
                .map(|refusal| refusal.error_type.as_str())
                .collect();
            assert_eq!(kinds, ["internal_server_error"; 4]);
        }
    }

    mod failures {
        use std::io;
        use std::sync::Arc;

        use betterlite_logging::passthrough_stream_lifecycle::failure::{
            StreamFailure, StreamFailureDispatch as _,
        };
        use betterlite_models::decisions::Json;

        use super::{created, server_state};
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
    }

    mod settings {
        use std::path::PathBuf;
        use std::sync::Arc;

        use betterlite_db::budget_permission_rows::JsonData;
        use rstest::rstest;

        use super::server_state;
        use crate::app::pass_through::routes::deps::config::{
            FileEndpoints, NoTeams, RoleSettings, file_endpoints,
        };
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
            let reader = RoleSettings {
                settings: Arc::clone(&state.shared.general_settings),
            };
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
}

mod sockets;

mod registration {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use axum::Router;
    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode, header};
    use axum::routing::get;
    use betterlite_config::loader::ConfigLoader;
    use rstest::rstest;
    use serde::Deserialize;
    use tower::ServiceExt as _;

    use crate::app::pass_through::{mount, mount_public};
    use crate::passthrough::route_registration::{
        PassThroughEndpoint, initialize_pass_through_endpoints,
    };
    use crate::routes::tests::{router, state_for};
    use crate::state::ServerState;

    const MASTER_KEY: &str = "sk-pass-through-master";
    const MASTER: &str = "general_settings:\n  master_key: sk-pass-through-master\n";
    const POST_ONLY: &str = r#"{"path": "/registration-post-only", "target": "http://127.0.0.1:9/post-only", "methods": ["POST"]}"#;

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

    #[rstest]
    #[case::without_a_key(None)]
    #[case::with_the_master_key(Some(MASTER_KEY))]
    #[tokio::test]
    async fn an_unknown_path_answers_not_found(#[case] key: Option<&str>) {
        let reply = call(booted(&server()), "GET", "/registration-no-such-route", key).await;
        assert_eq!(reply.status, StatusCode::NOT_FOUND);
        assert_eq!(detail(&reply), "Not Found");
    }

    #[tokio::test]
    async fn a_configured_endpoint_refuses_other_methods() {
        let state = server();
        let endpoint: PassThroughEndpoint = serde_json::from_str(POST_ONLY).unwrap();
        let shared = &state.shared;
        initialize_pass_through_endpoints(
            &shared.config_sync.pass_through.routes,
            &[endpoint],
            None,
            &shared.secrets,
            &shared.environment,
        )
        .unwrap();
        let path = "/registration-post-only";
        let reply = call(booted(&state), "GET", path, Some(MASTER_KEY)).await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(reply.allow.as_deref(), Some("POST"));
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
