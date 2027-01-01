use std::collections::BTreeMap;

use betterlite_server::state::shared::SharedCli;
use betterlite_server_management::pre_call::rewrites::CliOverrides;

#[tokio::test]
async fn handoff_proxy_config_from_file() {
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("config.yaml");
    fs::write(
        &file,
        "general_settings:\n  master_key: sk-test\nmodel_list: []\n",
    )
    .unwrap();
    let path = file.to_str().unwrap();
    let environment = [("CONFIG_FILE_PATH", path)];
    let with_file = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_file).await;
    let state = &handoff.started().proxy_config;
    assert_eq!(state.config_file_path, file);
    let general = &state.snapshot["general_settings"];
    assert_eq!(general.get("master_key").unwrap(), "sk-test");
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_cli_model_reaches_started() {
    let worker = r#"{"model": "gpt-cli", "temperature": 0.5, "api_base": "http://cli", "request_timeout": null}"#;
    let environment = [("WORKER_CONFIG", worker)];
    let with_model = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_model).await;
    let expected = SharedCli {
        user_model: Some("gpt-cli".to_owned()),
        cli_overrides: CliOverrides {
            temperature: Some(0.5_f64),
            request_timeout: None,
            max_tokens: None,
            api_base: Some("http://cli".to_owned()),
            headers: None,
        },
    };
    let started = handoff.started();
    assert_eq!(started.cli, expected);
    assert_eq!(started.outputs().cli, expected);
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_cli_max_tokens_and_headers_reach_started() {
    let worker = r#"{"model": "gpt-cli", "max_tokens": 64, "headers": {"x-cli": "1"}}"#;
    let environment = [("WORKER_CONFIG", worker)];
    let with_flags = HandoffSetup {
        environment: &environment,
        ..PLAIN
    };
    let handoff = start_handoff(with_flags).await;
    let overrides = &handoff.started().cli.cli_overrides;
    assert_eq!(overrides.max_tokens, Some(64));
    let headers = BTreeMap::from([("x-cli".to_owned(), "1".to_owned())]);
    assert_eq!(overrides.headers, Some(headers));
    assert_eq!(overrides.request_timeout, Some(600.0_f64));
    handoff.stop().await;
}

#[tokio::test]
async fn handoff_cli_model_without_a_config_file_installs_no_router() {
    let quick_start = [("WORKER_CONFIG", r#"{"model": "gpt-cli"}"#)];
    let bare = HandoffSetup {
        environment: &quick_start,
        ..PLAIN
    };
    let unrouted = start_handoff(bare).await;
    assert!(unrouted.started().router.get().is_none());
    unrouted.stop().await;
    let folder = tempfile::tempdir().unwrap();
    let file = folder.path().join("config.yaml");
    fs::write(&file, "model_list: []\n").unwrap();
    let worker = format!(r#"{{"config": "{}", "model": "gpt-cli"}}"#, file.display());
    let with_file = [("WORKER_CONFIG", worker.as_str())];
    let configured = HandoffSetup {
        environment: &with_file,
        ..PLAIN
    };
    let routed = start_handoff(configured).await;
    assert!(routed.started().router.get().is_some());
    routed.stop().await;
}
