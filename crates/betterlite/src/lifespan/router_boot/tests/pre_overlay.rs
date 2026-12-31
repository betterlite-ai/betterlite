use betterlite_cache::configuration::cache::Backend;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use rstest::rstest;
use secrecy::ExposeSecret;

use super::assert_redis_settings;
use super::support::{
    BootEnv, config_from, config_with_lookup, enable_cache, environment, inject_models,
    model_with_info, number, object, refused_port, run_without_cache, text,
};
use crate::config_boot::test_support::capture_logs;

const UNATTRIBUTED_PTU: &str = "PTU cost attribution is disabled";

#[tokio::test]
async fn pre_overlay_model_api_key_reads_the_process_environment() {
    let source = "model_list:\n  - model_name: overlay-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/ORACLE_KEY\n";
    let process = [("ORACLE_KEY", "process-key")];
    let env = BootEnv::new(environment(&[("ORACLE_KEY", "yaml-key")]))
        .with_references(environment(&process));
    let mut config = config_with_lookup(source, &process);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let installed = &snapshot.models[0];
    assert_eq!(
        installed.litellm_params.get("api_key"),
        Some(&Json::Text("process-key".to_owned()))
    );
    let params = JsonObject::from_iter([
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
        ("api_key".to_owned(), Json::Text("process-key".to_owned())),
    ]);
    let expected = generate_model_id("overlay-model", &params);
    assert_eq!(installed.id(), Some(expected.as_str()));
}

#[tokio::test]
async fn pre_overlay_model_info_id_reads_the_process_environment() {
    let source = "model_list:\n  - model_name: overlay-model\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: oracle-key\n    model_info:\n      id: os.environ/RES_ID\n";
    let process = [("RES_ID", "process-id")];
    let env =
        BootEnv::new(environment(&[("RES_ID", "yaml-id")])).with_references(environment(&process));
    let mut config = config_with_lookup(source, &process);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models[0].id(), Some("process-id"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_overlay_cache_params_host_reads_the_process_environment() {
    let port_guard = refused_port();
    let port = port_guard.address.port();
    let mut config = config_from("{}");
    let params = object(vec![
        ("type", text("redis")),
        ("host", text("os.environ/CACHE_HOST")),
        ("port", number(i64::from(port))),
    ]);
    enable_cache(&mut config, params);
    let env = BootEnv::new(environment(&[("CACHE_HOST", "localhost")]))
        .with_references(environment(&[("CACHE_HOST", "127.0.0.1")]));
    let boot = env.boot(&config).await.expect("the cache boots");
    let slot = boot.runtime.slot.get().expect("the response cache is set");
    let Backend::Redis(redis) = &slot.backend else {
        panic!("a redis response cache");
    };
    assert_redis_settings(redis, port, None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pre_overlay_redis_host_default_reads_the_overlay() {
    let port_guard = refused_port();
    let port = port_guard.address.port();
    let port_text = port.to_string();
    let mut config = config_from("{}");
    enable_cache(&mut config, object(vec![]));
    let env = BootEnv::new(environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", port_text.as_str()),
    ]))
    .with_references(environment(&[("REDIS_HOST", "localhost")]));
    let boot = env.boot(&config).await.expect("the cache boots");
    let slot = boot.runtime.slot.get().expect("the response cache is set");
    let Backend::Redis(redis) = &slot.backend else {
        panic!("a redis response cache");
    };
    assert_redis_settings(redis, port, None);
}

#[tokio::test]
async fn pre_overlay_search_tool_api_key_reads_the_process_environment() {
    let source = "search_tools:\n  - search_tool_id: tool-1\n    search_tool_name: web\n    litellm_params:\n      search_provider: tavily\n      api_key: os.environ/TAVILY_KEY\n";
    let process = [("TAVILY_KEY", "process-key")];
    let env = BootEnv::new(environment(&[("TAVILY_KEY", "yaml-key")]))
        .with_references(environment(&process));
    let mut config = config_with_lookup(source, &process);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let entries = router.search_tools.entries();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0]
            .litellm_params
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("process-key")
    );
}

#[rstest]
#[case::set_by_environment_variables(&[], &[(PTU_COST_ATTRIBUTION_ENV_VAR, "True")], false)]
#[case::cleared_by_environment_variables(
    &[(PTU_COST_ATTRIBUTION_ENV_VAR, "True")],
    &[(PTU_COST_ATTRIBUTION_ENV_VAR, "False")],
    true
)]
#[tokio::test]
async fn pre_overlay_ptu_flag_reads_the_overlay(
    #[case] process: &[(&str, &str)],
    #[case] overlay: &[(&str, &str)],
    #[case] warns: bool,
) {
    let (captured, _log_guard) = capture_logs();
    let env = BootEnv::new(environment(overlay)).with_references(environment(process));
    let mut config = config_from("{}");
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("api_key", text("oracle-key")),
    ]);
    let info = object(vec![
        ("id", text("ptu-deployment")),
        ("ptu_count", number(2)),
        ("cost_per_ptu_per_hour", number(3)),
        ("ptu_effective_from", text("2026-01-01T00:00:00+00:00")),
        ("team_id", text("team-a")),
    ]);
    inject_models(
        &mut config,
        vec![model_with_info("ptu-model", params, info)],
    );
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    assert_eq!(env.router().unwrap().ptu_cost_attribution, !warns);
    assert_eq!(
        config.sections.deployment_construction.ptu_cost_attribution,
        !warns
    );
    assert_eq!(captured.contents().contains(UNATTRIBUTED_PTU), warns);
}
