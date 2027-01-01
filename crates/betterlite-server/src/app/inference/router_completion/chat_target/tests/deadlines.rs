use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
#[cfg(target_os = "linux")]
use std::{fs, path::Path, process::Command};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::router_observations::logged::request_facts;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::correlation::CallOutcome;
use betterlite_sdk::call_wrapper::target::CallTarget as _;
use betterlite_sdk::router_completion::types::{AsyncAnswer, Deployment};
#[cfg(target_os = "linux")]
use futures_util::future::join;
use rstest::rstest;
use serde_json::Number;
#[cfg(target_os = "linux")]
use tokio::net::unix::pipe::{OpenOptions, Sender};
use tokio::time::Instant;
#[cfg(target_os = "linux")]
use tokio::time::{sleep, timeout};

use super::{ANSWER, answering, assert_bearer, attempt, installed, live_state, target, upsert};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_completion::identity::catalog::installed_rows;
use crate::app::inference::router_completion::identity::{
    STARTUP_INDEX, TLS_INITIALIZATION, startup_ids, startup_row,
};
use crate::app::inference::router_completion::router_completion;
use crate::app::inference::router_completion::tests::startup::loaded_state;
use crate::app::inference::router_completion::tests::{chat_request, install_router, state_from};
use crate::app::inference::user_router::UserRouterSource;
use crate::state::ServerState;

#[rstest]
#[case::caller_request_timeout("timeout: 5", r#","request_timeout":0.1"#, true)]
#[case::caller_timeout_wins("timeout: 0.1", r#","timeout":5,"request_timeout":0.1"#, false)]
#[case::deployment_default("timeout: 0.1", "", true)]
#[case::deployment_request("request_timeout: 0.1", "", true)]
#[case::caller_over_deployment_request("request_timeout: 0.1", r#","request_timeout":5"#, false)]
#[case::unused_stream_timeout("timeout: 5", r#","stream_timeout":-1.0"#, false)]
#[case::unused_request_timeout("timeout: 0.1", r#","timeout":5,"request_timeout":-1.0"#, false)]
#[tokio::test]
async fn assembled_router_selects_timeout_before_merging_deployment_params(
    #[case] deployment: &str,
    #[case] options: &str,
    #[case] timed_out: bool,
) {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let yaml = format!(
        "model_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, {deployment}, api_key: configured, api_base: 'http://{}/v1'}}\nrouter_settings:\n  num_retries: 0\n",
        upstream.address
    );
    let state = state_from(&yaml, &BTreeMap::new());
    let startup = state.executor.deployments[0].timeout;
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let request = serde_json::from_str(&format!(
        r#"{{"model":"chat","messages":[{{"role":"user","content":"hi"}}]{options}}}"#
    ))
    .unwrap();
    let result = router.acompletion(request, None, None).await;
    if timed_out {
        let Err(error) = result else {
            panic!("the shorter deadline must expire before the response");
        };
        assert_eq!(error.class.metadata().status_code, 408);
    } else {
        assert!(matches!(result.unwrap(), AsyncAnswer::Response(_)));
    }
    assert_bearer(upstream, "configured");
    assert_eq!(state.executor.deployments[0].timeout, startup);
}

#[tokio::test]
async fn live_row_ignores_invalid_timeouts_outside_the_selected_precedence_chain() {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let state = installed(upstream.address);
    let router = router_completion(&state).unwrap().completion;
    let params = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"live-key","timeout":-1,"stream_timeout":-1,"request_timeout":-1}}"#,
        upstream.address
    );
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: "live".to_owned(),
            model_info: serde_json::from_str(r#"{"id":"live-entry","db_model":true}"#).unwrap(),
            litellm_params: serde_json::from_str(&params).unwrap(),
            extra: RequestMap::new(),
        },
    );
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("live".to_owned()));
    request.insert("timeout".to_owned(), Json::Number(Number::from(5_u32)));
    let result = router.acompletion(request, None, None).await.unwrap();
    assert!(matches!(result, AsyncAnswer::Response(_)));
    assert_bearer(upstream, "live-key");
}

#[tokio::test]
async fn user_router_applies_its_own_deployment_request_timeout() {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let users = UserRouterSource {
        state: installed(upstream.address),
    };
    let config = format!(
        r#"{{"model_list":[{{"model_name":"chat","litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"user-key","request_timeout":0.1}}}}],"num_retries":0}}"#,
        upstream.address
    );
    let user = users
        .build(serde_json::from_str(&config).unwrap())
        .await
        .unwrap();
    let router = &user.calls.completion;
    let Err(error) = router.acompletion(chat_request(), None, None).await else {
        panic!("user deployment request_timeout was dropped");
    };
    assert_eq!(error.class.metadata().status_code, 408);
    assert_bearer(upstream, "user-key");
}

#[rstest]
#[case::with_provider(0, "10.0")]
#[case::without_provider(1, "0.1")]
#[case::same_model_long_timeout(2, "5.0")]
#[tokio::test]
async fn user_router_timeouts_follow_the_admitted_ids(#[case] index: usize, #[case] seconds: &str) {
    let users = UserRouterSource {
        state: installed("127.0.0.1:1".parse().unwrap()),
    };
    let config = serde_json::from_str(r#"{"model_list":[
        {"model_name":"chat","litellm_params":{"model":"openai/gpt-4o","custom_llm_provider":"openai"}},
        {"model_name":"chat","litellm_params":{"model":"openai/gpt-4o","request_timeout":0.1}},
        {"model_name":"chat","litellm_params":{"model":"openai/gpt-4o","request_timeout":5}}
    ],"timeout":10}"#).unwrap();
    let user = users.build(config).await.unwrap();
    let catalog = user.router.get().unwrap().catalog_snapshot();
    assert_eq!(catalog.models.len(), 3);
    let expected = [
        r#"{"model":"openai/gpt-4o","custom_llm_provider":"openai"}"#,
        r#"{"model":"openai/gpt-4o","request_timeout":0.1}"#,
        r#"{"model":"openai/gpt-4o","request_timeout":5}"#,
    ];
    let id = generate_model_id("chat", &serde_json::from_str(expected[index]).unwrap());
    let row = &catalog.models[index];
    assert_eq!(row.id(), Some(id.as_str()));
    let deployment = Deployment {
        model_name: row.model_name.clone(),
        model_info: row.model_info.clone(),
        litellm_params: row.litellm_params.clone(),
    };
    let mut request = chat_request();
    let clients = &user.calls.completion.parts.clients;
    clients.update(&deployment, &mut request).unwrap();
    assert_eq!(
        request.get("timeout"),
        Some(&serde_json::from_str::<Json>(seconds).unwrap())
    );
}

#[rstest]
#[case::timeout("timeout", false)]
#[case::request_timeout("request_timeout", false)]
#[case::stream_timeout("stream_timeout", true)]
#[tokio::test]
async fn live_deployment_applies_the_timeout_resolved_as_text(
    #[case] field: &str,
    #[case] stream: bool,
) {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let state = installed(upstream.address);
    let router = router_completion(&state).unwrap().completion;
    let params = format!(
        r#"{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"database-key","{field}":"0.1"}}"#,
        upstream.address
    );
    upsert(
        &state.shared.router,
        DeploymentSpec {
            model_name: "live".to_owned(),
            model_info: serde_json::from_str(r#"{"id":"live-entry","db_model":true}"#).unwrap(),
            litellm_params: serde_json::from_str(&params).unwrap(),
            extra: RequestMap::new(),
        },
    );
    let mut request = chat_request();
    request.insert("model".to_owned(), Json::Text("live".to_owned()));
    request.insert("stream".to_owned(), Json::Bool(stream));
    let Err(error) = router.acompletion(request, None, None).await else {
        panic!("the database deployment must expire before the delayed response");
    };
    assert_eq!(error.class.metadata().status_code, 408);
    assert_bearer(upstream, "database-key");
}

#[rstest]
#[case::invalid("not-a-duration")]
#[case::negative("-1")]
#[case::overflow("1e350")]
#[tokio::test]
async fn invalid_live_timeout_names_the_field_without_echoing_its_value(#[case] value: &str) {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let router = router_completion(&state).unwrap().completion;
    let deployment = Deployment {
        model_name: "live".to_owned(),
        model_info: serde_json::from_str(r#"{"id":"live-entry","db_model":true}"#).unwrap(),
        litellm_params: RequestMap::from([("timeout".to_owned(), Json::Text(value.to_owned()))]),
    };
    let error = router
        .parts
        .clients
        .update(&deployment, &mut chat_request())
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "the timeout value must be a non-negative number of seconds"
    );
}

#[rstest]
#[case::first("one", false, "0.5")]
#[case::second("two", false, "0.1")]
#[case::live("two", true, "3.0")]
#[case::configured_database("three", true, "0.25")]
#[tokio::test]
async fn startup_request_timeout_belongs_only_to_the_selected_row(
    #[case] id: &str,
    #[case] database: bool,
    #[case] seconds: &str,
) {
    let yaml = "router_settings: {timeout: 3}
model_list:
  - model_name: chat
    model_info: {id: one}
    litellm_params: {model: openai/gpt-4o, request_timeout: 0.5}
  - model_name: chat
    model_info: {id: two}
    litellm_params: {model: openai/gpt-4o, request_timeout: 0.1}
  - model_name: chat
    model_info: {id: three, db_model: true}
    litellm_params: {model: openai/gpt-4o, request_timeout: 0.25}";
    let state = state_from(yaml, &BTreeMap::new());
    assert!(install_router(&state, false));
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let row = &catalog.models[catalog.id_index[id]];
    let deployment = Deployment {
        model_name: row.model_name.clone(),
        model_info: serde_json::from_str(&format!(r#"{{"id":"{id}","db_model":{database}}}"#))
            .unwrap(),
        litellm_params: if id == "two" && database {
            serde_json::from_str(r#"{"model":"openai/gpt-4o"}"#).unwrap()
        } else {
            row.litellm_params.clone()
        },
    };
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&deployment, &mut request)
        .unwrap();
    let index = catalog.id_index[id];
    let expected_position = if id == "two" && database {
        Json::Null
    } else {
        Json::Number(Number::from(index))
    };
    assert_eq!(request[STARTUP_INDEX], expected_position);
    let expected = serde_json::from_str::<Json>(seconds).unwrap();
    assert_eq!(request.get("timeout"), Some(&expected));
}

fn file_timeout_router(address: SocketAddr, wait: &str) -> (Arc<ServerState>, String) {
    let yaml = format!(
        "environment_variables: {{WAIT: '5'}}\nmodel_list:\n  - model_name: chat\n    litellm_params: {{model: openai/gpt-4o, api_base: 'http://{address}/v1', api_key: file-key, request_timeout: os.environ/WAIT}}\nrouter_settings:\n  num_retries: 0\n"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::from([("WAIT".to_owned(), wait.to_owned())]),
    }
    .load(&yaml)
    .unwrap();
    let exported = BTreeMap::from([("WAIT".to_owned(), "5".to_owned())]);
    let state = Arc::new(loaded_state(&config, &exported));
    *state.shared.live_secrets.environment.try_lock().unwrap() = exported.clone();
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let entry = &mut parts.entries[0];
    entry
        .litellm_params
        .insert("request_timeout".to_owned(), Json::Text(wait.to_owned()));
    let id = generate_model_id(&entry.model_name, &entry.litellm_params);
    assert_eq!(parts.generated_ids, [Some(id.clone())]);
    let built = ProxyRouter::build(parts).unwrap();
    assert!(state.shared.router.install(built));
    (state, id)
}

#[tokio::test]
async fn canonical_timeout_keeps_the_file_id_as_the_executor_key() {
    let (state, id) = file_timeout_router("127.0.0.1:1".parse().unwrap(), "0.1");
    assert_eq!(state.executor.deployments[0].model_id, id);
}

#[tokio::test]
async fn validated_timeout_is_indexed_by_the_original_text_id() {
    let (state, id) = file_timeout_router("127.0.0.1:1".parse().unwrap(), "0.10");
    let router = router_completion(&state).unwrap().completion;
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let row = &catalog.models[catalog.id_index[&id]];
    let deployment = Deployment {
        model_name: row.model_name.clone(),
        model_info: row.model_info.clone(),
        litellm_params: row.litellm_params.clone(),
    };
    let mut request = chat_request();
    router
        .parts
        .clients
        .update(&deployment, &mut request)
        .unwrap();
    assert_eq!(request[STARTUP_INDEX], Json::Number(Number::from(0_u32)));
    assert_eq!(
        request.get("timeout"),
        Some(&serde_json::from_str::<Json>("0.1").unwrap())
    );
}

#[rstest]
#[case::different_duration("os.environ/WAIT", "", "chat", "0.2", "file-key")]
#[case::different_key("os.environ/WAIT", "", "chat", "0.10", "other-key")]
#[case::different_group("os.environ/WAIT", "", "other", "0.10", "file-key")]
#[case::explicit_id(
    "os.environ/WAIT",
    "model_info: {id: fixed}, ",
    "chat",
    "0.10",
    "file-key"
)]
#[case::literal("0.1", "", "chat", "0.10", "file-key")]
fn catalog_text_cannot_alias_an_unrelated_file_row(
    #[case] configured: &str,
    #[case] info: &str,
    #[case] group: &str,
    #[case] wait: &str,
    #[case] key: &str,
) {
    let yaml = format!(
        "environment_variables: {{WAIT: '5'}}\nmodel_list:\n  - {{model_name: chat, {info}litellm_params: {{model: openai/gpt-4o, api_key: file-key, request_timeout: {configured}}}}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::from([("WAIT".to_owned(), "0.10".to_owned())]),
    }
    .load(&yaml)
    .unwrap();
    let params = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","api_key":"{key}","request_timeout":"{wait}"}}"#
    ))
    .unwrap();
    let id = generate_model_id(group, &params);
    let mut catalog = DeploymentCatalog::default();
    catalog.push(DeploymentSpec {
        model_name: group.to_owned(),
        model_info: RequestMap::from([("id".to_owned(), Json::Text(id))]),
        litellm_params: params,
        extra: RequestMap::new(),
    });
    assert!(installed_rows(&config, &catalog, &startup_ids(&config)).is_empty());
}

#[rstest]
#[case::ordinary("0.1")]
#[case::trailing_zero("0.10")]
#[case::exponent("1e-1")]
#[tokio::test]
async fn file_router_uses_the_pre_export_request_timeout_for_a_text_reference(#[case] wait: &str) {
    let response = reply("200 OK", &[("content-type", "application/json")], ANSWER);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let (state, id) = file_timeout_router(upstream.address, wait);
    let catalog = state.shared.router.get().unwrap().catalog_snapshot();
    let selected = installed_rows(&state.config, &catalog, &startup_ids(&state.config));
    let spec = &catalog.models[0];
    assert_eq!(spec.id(), Some(id.as_str()));
    assert_eq!(
        startup_row(&selected, &spec.model_info, "chat", &spec.litellm_params)
            .unwrap()
            .1
            .index,
        0
    );
    let router = router_completion(&state).unwrap().completion;
    let handle = logging(0.0);
    let Err(error) = router
        .acompletion(chat_request(), Some(&handle), None)
        .await
    else {
        panic!("the file deployment must expire before the response");
    };
    assert_eq!(error.class.metadata().status_code, 408);
    let logged = handle.state.lock().unwrap().litellm_params.clone();
    assert_eq!(request_facts(&logged).deployment_id, Some(id.as_str()));
    assert_bearer(upstream, "file-key");
}

#[rstest]
#[case::deployment("0.75", "", "0.75")]
#[case::caller("0.75", r#","stream_timeout":0.25"#, "0.25")]
#[case::invalid_deployment("-1", r#","stream_timeout":0.25"#, "0.25")]
#[tokio::test]
async fn routed_stream_keeps_the_selected_clients_slot_and_stream_deadline(
    #[case] configured: &str,
    #[case] caller: &str,
    #[case] seconds: &str,
) {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let router = router_completion(&state).unwrap().completion;
    let clients = &router.parts.clients;
    let deployment = Deployment {
        model_name: "chat".to_owned(),
        model_info: serde_json::from_str(r#"{"id":"dep-one"}"#).unwrap(),
        litellm_params: serde_json::from_str(&format!(
            r#"{{"model":"openai/gpt-4o","timeout":-1,"stream_timeout":{configured},"max_parallel_requests":1}}"#
        )).unwrap(),
    };
    let body = format!(r#"{{"stream":true,"request_timeout":-1{caller}}}"#);
    let mut request = serde_json::from_str(&body).unwrap();
    clients.update(&deployment, &mut request).unwrap();
    let expected = serde_json::from_str::<Json>(seconds).unwrap();
    assert_eq!(request.get("timeout"), Some(&expected));
    assert_eq!(request.get("stream_timeout"), Some(&expected));
    let Json::Object(blocking) = clients.sync_client(&deployment, &request) else {
        panic!("missing synchronous client");
    };
    let Json::Object(streaming) = clients.async_client(&deployment, &request) else {
        panic!("missing asynchronous client");
    };
    assert_eq!(
        blocking.get("client_type"),
        Some(&Json::Text("sync".to_owned()))
    );
    assert_eq!(
        streaming.get("client_type"),
        Some(&Json::Text("async".to_owned()))
    );
    let slot = clients.slot(&deployment, &request).unwrap().unwrap();
    assert!(clients.slot(&deployment, &request).is_err());
    slot.release();
}

#[tokio::test]
async fn direct_stream_uses_the_completion_timeout() {
    let events = concat!(
        r#"data: {"id":"c","object":"chat.completion.chunk","created":7,"model":"gpt-4o","choices":[{"index":0,"delta":{"content":"delayed"},"finish_reason":"stop"}]}"#,
        "\n\ndata: [DONE]\n\n"
    );
    let response = reply("200 OK", &[("content-type", "text/event-stream")], events);
    let upstream = serve(response, Duration::from_millis(500)).unwrap();
    let state = installed(upstream.address);
    let request: RequestMap = serde_json::from_str(&format!(
        r#"{{"model":"openai/gpt-4o","messages":[{{"role":"user","content":"hi"}}],
        "api_base":"http://{}/v1","api_key":"direct-key","stream":true,"timeout":5,"stream_timeout":0.1}}"#,
        upstream.address
    )).unwrap();
    let answer = target(&state).call(request, None).await.unwrap();
    let CallOutcome::ChatStream(stream) = answer else {
        panic!("the delayed upstream should return a stream");
    };
    assert!(
        serde_json::to_string(&stream.model_response)
            .unwrap()
            .contains("delayed")
    );
    assert_bearer(upstream, "direct-key");
}

#[tokio::test(start_paused = true)]
async fn tls_override_wait_is_bounded_by_the_selected_deadline() {
    let upstream = answering();
    let state = installed(upstream.address);
    let chat = target(&state);
    let mut request = attempt(r#","model_info":{"id":"dep-one"},"ssl_verify":false,"timeout":0.1"#);
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    let guard = TLS_INITIALIZATION.lock().await;
    let start = Instant::now();
    let error = chat.call(request, None).await.unwrap_err();
    drop(guard);
    assert_eq!(error.class.metadata().status_code, 408);
    assert_eq!(start.elapsed(), Duration::from_millis(100));
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[cfg(target_os = "linux")]
fn tls_sources(ca: &Path) -> (UserRouterSource, UserRouterSource) {
    let mut variables = BTreeMap::from([("SSL_VERIFY".to_owned(), "false".to_owned())]);
    let config = "model_list: [{model_name: chat, litellm_params: {model: openai/gpt-4o}}]";
    let clean = UserRouterSource {
        state: live_state(config, &variables),
    };
    variables.insert("SSL_CERT_FILE".to_owned(), ca.to_str().unwrap().to_owned());
    let blocked = UserRouterSource {
        state: live_state(config, &variables),
    };
    (blocked, clean)
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn user_router_overrides_share_the_blocking_initialization_permit() {
    let upstream = answering();
    let workspace = tempfile::tempdir().unwrap();
    let ca = workspace.path().join("blocked-ca.pem");
    assert!(Command::new("mkfifo").arg(&ca).status().unwrap().success());
    let (blocked, clean) = tls_sources(&ca);
    let configuration: Json = serde_json::from_str(&format!(
        r#"{{"model_list":[{{"model_name":"chat","litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"user-key","ssl_verify":false,"timeout":0.1}}}}],"num_retries":0,"disable_cooldowns":true}}"#,
        upstream.address
    )).unwrap();
    let first = blocked.build(configuration.clone()).await.unwrap();
    let second = clean.build(configuration).await.unwrap();
    let mut request = chat_request();
    request.insert("ssl_verify".to_owned(), Json::Bool(true));
    let mut longer = request.clone();
    longer.insert("timeout".to_owned(), Json::Number(Number::from(2_u32)));
    // Opening the writer acknowledges the real TLS job's File::open. Holding it prevents EOF.
    let (writer, first_result) = join(
        ca_writer(&ca),
        first
            .calls
            .completion
            .acompletion(longer.clone(), None, None),
    )
    .await;
    assert_eq!(
        first_result.err().unwrap().class.metadata().status_code,
        408
    );
    let available = &second.calls.completion;
    let second_result = available.acompletion(request, None, None).await;
    assert_eq!(
        second_result.err().unwrap().class.metadata().status_code,
        408
    );
    drop(writer);
    available.acompletion(longer, None, None).await.unwrap();
    assert_bearer(upstream, "user-key");
}

#[cfg(target_os = "linux")]
async fn ca_writer(path: &Path) -> Sender {
    let options = OpenOptions::new();
    let opening = async {
        loop {
            if let Ok(writer) = options.open_sender(path) {
                return writer;
            }
            sleep(Duration::from_millis(5)).await;
        }
    };
    if let Ok(writer) = timeout(Duration::from_secs(3), opening).await {
        return writer;
    }
    // Wake a late reader before cleanup so a failed assertion cannot leave an open blocked.
    let cleanup = OpenOptions::new()
        .read_write(true)
        .open_sender(path)
        .unwrap();
    fs::remove_file(path).unwrap();
    drop(cleanup);
    panic!("the first router's TLS job never opened the CA file");
}

#[tokio::test]
async fn tls_override_reports_a_client_build_failure() {
    let variables = BTreeMap::from([("SSL_CERT_FILE".to_owned(), "absent-ca.pem".to_owned())]);
    let source = "litellm_settings: {ssl_verify: false}
model_list:
  - model_name: chat
    model_info: {id: shared}
    litellm_params: {model: openai/gpt-4o, ssl_verify: false}";
    let state = live_state(source, &variables);
    let chat = target(&state);
    let mut request = attempt(r#","model_info":{"id":"shared"},"ssl_verify":true"#);
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    let error = chat.call(request, None).await.unwrap_err();
    assert!(error.to_string().contains("TLS client"));
}

#[tokio::test]
async fn tls_override_cannot_start_after_transport_shutdown() {
    let state = installed("127.0.0.1:1".parse().unwrap());
    let chat = target(&state);
    let mut request = attempt(r#","model_info":{"id":"dep-one"},"ssl_verify":false"#);
    request.insert(STARTUP_INDEX.to_owned(), Json::Number(Number::from(0_u32)));
    state
        .shared
        .http
        .drain(Duration::from_secs(1))
        .await
        .unwrap();
    let error = chat.call(request, None).await.unwrap_err();
    assert!(error.to_string().contains("closed"));
    assert_eq!(chat.picker.rows.pool.client_count(), 0);
}
