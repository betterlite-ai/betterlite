#![cfg(test)]

pub(crate) mod support;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use betterlite_cache::configuration::backend_construction::BackendConstructionError;
use betterlite_cache::configuration::cache::Backend;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_connection_settings::error::RedisSettingsError;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server::proxy_router::handle::RouterHandle;
use betterlite_server_ops::cache_settings_update::manager::{CacheParams, CacheReinitError};
use betterlite_server_ops::deployment_checks::DeploymentCheckError;
use secrecy::ExposeSecret;
use serde_json::Number;

use self::support::{
    AttachCall, BootEnv, boolean, config_from, config_object, enable_cache, enable_cache_with_auth,
    environment, existing_router, inject, inject_models, list, model, model_with_info, number,
    object, raw_model_id, raw_model_info, redis_params, refused_port, run_without_cache,
    standalone_cache, text,
};
use super::RouterBootError;
use super::cache;
use super::plugins;
use super::raw;
use crate::config_boot::test_support::{capture_logs, managed_state, secret_lookup};
use crate::db_object_sync::search_tools::error::SearchToolsError;

const HEURISTIC_LIMIT_MESSAGE: &str = "config.yaml model_list: At most 1 auto-router(s) with classifier_type 'heuristic_v2' can be registered but this would make 2. Use classifier_type 'heuristic' for this router or remove an existing heuristic_v2 router. A LiteLLM license with the 'auto_router' feature lifts the limit.";

fn assert_redis_settings(cache: &RedisCache, port: u16, password: Option<&str>) {
    let settings = &cache.transport.settings;
    assert_eq!(settings.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(settings.port, Some(i64::from(port)));
    assert_eq!(
        settings.password.as_ref().map(ExposeSecret::expose_secret),
        password
    );
}

fn assert_redis_defaults(params: &CacheParams) {
    assert_eq!(params.get("type"), Some(&Json::Text("redis".to_owned())));
    assert_eq!(
        params.get("host"),
        Some(&Json::Text("127.0.0.1".to_owned()))
    );
    assert_eq!(params.get("port"), Some(&Json::Text("6390".to_owned())));
    assert_eq!(
        params.get("password"),
        Some(&Json::Text("secret".to_owned()))
    );
}

fn heuristic_v2_model(name: &str) -> ConfigValue {
    let router_config = object(vec![("classifier_type", text("heuristic_v2"))]);
    let params = object(vec![
        ("model", text("auto_router/complexity_router")),
        ("max_agentic_loops", number(0)),
        ("complexity_router_config", router_config),
    ]);
    model(name, params)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_true_resolves_os_environ_password_and_returned_redis_wins() {
    let port_guard = refused_port();
    let port = port_guard.address.port();
    let mut config = config_from("{}");
    enable_cache(
        &mut config,
        redis_params(port, Some("os.environ/REDIS_PASSWORD")),
    );
    let env = BootEnv::new(environment(&[("REDIS_PASSWORD", "resolved-password")]));
    let boot = env.boot(&config).expect("the cache boots");
    let slot = boot.runtime.slot.get().expect("the response cache is set");
    let Backend::Redis(redis) = &slot.backend else {
        panic!("a redis response cache");
    };
    assert_redis_settings(redis, port, Some("resolved-password"));
    let usage = boot.usage_redis.as_ref().expect("the usage redis is set");
    assert_redis_settings(usage, port, Some("resolved-password"));
    let runtime_usage = boot
        .runtime
        .usage_redis()
        .expect("the runtime holds the usage redis");
    assert!(Arc::ptr_eq(usage, &runtime_usage));
    assert_eq!(
        env.caches.spend.calls(),
        vec![AttachCall::Attached { default_ttl: None }]
    );
    assert_eq!(
        env.caches.cli.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(600.0_f64),
        }]
    );
    assert_eq!(env.caches.config.target.calls(), vec![AttachCall::Replaced]);
    assert!(env.caches.auth.calls().is_empty());
    let spent = env.caches.spend.caches();
    assert_eq!(spent.len(), 1);
    assert!(Arc::ptr_eq(&spent[0], usage));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_true_resolves_password_through_the_secret_lookup() {
    let port_guard = refused_port();
    let port = port_guard.address.port();
    let mut config = config_from("{}");
    enable_cache(
        &mut config,
        redis_params(port, Some("os.environ/REDIS_PASSWORD")),
    );
    let env = BootEnv::new(environment(&[]))
        .with_secrets(secret_lookup(Some(managed_state(Some("managed-password")))));
    let boot = env.boot(&config).expect("the cache boots");
    let slot = boot.runtime.slot.get().expect("the response cache is set");
    let Backend::Redis(redis) = &slot.backend else {
        panic!("a redis response cache");
    };
    assert_redis_settings(redis, port, Some("managed-password"));
    let usage = boot.usage_redis.as_ref().expect("the usage redis is set");
    assert_redis_settings(usage, port, Some("managed-password"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_true_with_auth_cache_attaches_the_auth_target() {
    let (captured, _log_guard) = capture_logs();
    let port_guard = refused_port();
    let port = port_guard.address.port();
    let mut config = config_from("{}");
    enable_cache_with_auth(&mut config, redis_params(port, None));
    let env = BootEnv::new(environment(&[]));
    let boot = env.boot(&config).expect("the cache boots");
    assert!(captured.contents().contains("Set Cache on LiteLLM Proxy"));
    let usage = boot.usage_redis.as_ref().expect("the usage redis is set");
    assert_redis_settings(usage, port, None);
    assert_eq!(
        env.caches.auth.calls(),
        vec![AttachCall::Attached { default_ttl: None }]
    );
    let attached = env.caches.auth.caches();
    assert_eq!(attached.len(), 1);
    assert!(Arc::ptr_eq(&attached[0], usage));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_usage_redis_wins_over_the_response_cache_backend() {
    let (initial, _initial_refused) = standalone_cache().await;
    let port_guard = refused_port();
    let mut config = config_from("{}");
    enable_cache(
        &mut config,
        redis_params(port_guard.address.port(), Some("response-password")),
    );
    let env = BootEnv::new(environment(&[])).with_usage(Arc::clone(&initial));
    let boot = env.boot(&config).expect("the cache boots");
    assert!(boot.runtime.slot.get().is_some());
    let usage = boot
        .usage_redis
        .as_ref()
        .expect("the startup usage redis wins");
    assert!(Arc::ptr_eq(usage, &initial));
    let attached = env.caches.spend.caches();
    assert_eq!(attached.len(), 1);
    assert!(Arc::ptr_eq(&attached[0], &initial));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_true_with_empty_params_uses_redis_environment_defaults() {
    let port_guard = refused_port();
    let port = port_guard.address.port();
    let port_text = port.to_string();
    let mut config = config_from("{}");
    enable_cache(&mut config, object(vec![]));
    let env = BootEnv::new(environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", port_text.as_str()),
        ("REDIS_PASSWORD", "env-password"),
    ]));
    let boot = env.boot(&config).expect("the cache boots");
    let slot = boot.runtime.slot.get().expect("the response cache is set");
    let Backend::Redis(redis) = &slot.backend else {
        panic!("a redis response cache");
    };
    assert_redis_settings(redis, port, Some("env-password"));
}

#[test]
fn cache_params_default_to_redis_environment_values_when_empty_or_absent() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", "6390"),
        ("REDIS_PASSWORD", "secret"),
    ]);
    let missing = config_object(vec![("cache", boolean(true))]);
    let null_params = config_object(vec![("cache_params", ConfigValue::Null)]);
    let empty_params = config_object(vec![("cache_params", object(vec![]))]);
    assert_redis_defaults(&cache::params(None, &secrets, &vars).expect("missing settings default"));
    assert_redis_defaults(
        &cache::params(Some(&missing), &secrets, &vars).expect("missing params default"),
    );
    assert_redis_defaults(
        &cache::params(Some(&null_params), &secrets, &vars).expect("null params default"),
    );
    assert_redis_defaults(
        &cache::params(Some(&empty_params), &secrets, &vars).expect("empty params default"),
    );
}

#[test]
fn cache_params_defaults_omit_an_unset_password() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[]);
    let params = cache::params(None, &secrets, &vars).expect("the empty defaults resolve");
    assert_eq!(params.get("type"), Some(&Json::Text("redis".to_owned())));
    assert_eq!(params.get("host"), Some(&Json::Null));
    assert_eq!(params.get("port"), Some(&Json::Null));
    assert_eq!(params.get("password"), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cache_true_with_redis_without_a_target_stops_startup() {
    let mut config = config_from("{}");
    enable_cache(&mut config, object(vec![("type", text("redis"))]));
    let env = BootEnv::new(environment(&[]));
    let error = match env.boot(&config) {
        Ok(_) => panic!("the startup must stop"),
        Err(error) => error,
    };
    assert!(matches!(
        &error,
        RouterBootError::Cache(CacheReinitError::Init {
            source: BackendConstructionError::Redis {
                source: RedisCacheError::Settings(RedisSettingsError::MissingTarget),
            },
        })
    ));
    assert_eq!(
        error.to_string(),
        "the cache could not be initialised: the redis cache could not be created"
    );
    assert!(env.caches.spend.calls().is_empty());
    assert!(env.caches.cli.calls().is_empty());
    assert!(env.caches.config.target.calls().is_empty());
}

#[test]
fn cache_params_and_litellm_settings_shape_errors_stop_startup() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[]);
    let bad_params = config_object(vec![
        ("cache", boolean(true)),
        ("cache_params", text("redis")),
    ]);
    let params_error =
        cache::params(Some(&bad_params), &secrets, &vars).expect_err("text params fail");
    assert!(matches!(params_error, RouterBootError::CacheParamsShape));
    assert_eq!(
        params_error.to_string(),
        "litellm_settings.cache_params must be an object"
    );
    let mut config = config_from("{}");
    inject(&mut config, "litellm_settings", text("invalid"));
    let env = BootEnv::new(vars);
    let boot_error = match env.boot(&config) {
        Ok(_) => panic!("a non-object litellm_settings stops startup"),
        Err(error) => error,
    };
    assert!(matches!(boot_error, RouterBootError::LitellmSettingsShape));
    assert_eq!(boot_error.to_string(), "litellm_settings must be an object");
}

#[test]
fn resolve_params_resolves_environment_references() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[("REDIS_PASSWORD", "resolved"), ("FLAG", "true")]);
    let entries = config_object(vec![
        ("password", text("os.environ/REDIS_PASSWORD")),
        ("flag", text("os.environ/FLAG")),
        ("missing", text("os.environ/MISSING")),
        ("plain", text("literal")),
    ]);
    let params = cache::resolve_cache_entries(&entries, &secrets, &vars).expect("params resolve");
    assert_eq!(
        params.get("password"),
        Some(&Json::Text("resolved".to_owned()))
    );
    assert_eq!(params.get("flag"), Some(&Json::Bool(true)));
    assert_eq!(params.get("missing"), Some(&Json::Null));
    assert_eq!(params.get("plain"), Some(&Json::Text("literal".to_owned())));
}

#[test]
fn resolve_params_converts_non_string_values_without_resolving_them() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[]);
    let nested = object(vec![("key", text("os.environ/UNTOUCHED"))]);
    let entries = config_object(vec![
        ("count", number(7)),
        ("enabled", boolean(true)),
        ("nothing", ConfigValue::Null),
        ("items", list(vec![text("os.environ/UNTOUCHED"), number(2)])),
        ("nested", nested),
    ]);
    let params = cache::resolve_cache_entries(&entries, &secrets, &vars).expect("params resolve");
    assert_eq!(
        params.get("count"),
        Some(&Json::Number(Number::from(7_i64)))
    );
    assert_eq!(params.get("enabled"), Some(&Json::Bool(true)));
    assert_eq!(params.get("nothing"), Some(&Json::Null));
    assert_eq!(
        params.get("items"),
        Some(&Json::List(vec![
            Json::Text("os.environ/UNTOUCHED".to_owned()),
            Json::Number(Number::from(2_i64)),
        ]))
    );
    let Some(Json::Object(nested_params)) = params.get("nested") else {
        panic!("nested stays an object");
    };
    assert_eq!(
        nested_params.get("key"),
        Some(&Json::Text("os.environ/UNTOUCHED".to_owned()))
    );
}

#[test]
fn secret_lookup_errors_surface_as_router_boot_errors() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[]);
    let error = raw::resolve_secret_text("os.environ/oidc/env/MISSING", &secrets, &vars)
        .expect_err("the oidc secret fails");
    assert!(matches!(
        &error,
        RouterBootError::Secret(SecretLookupError::EnvironmentVariableMissing { name })
            if name == "MISSING"
    ));
    assert_eq!(error.to_string(), "Environment variable MISSING not found");
}

#[test]
fn litellm_settings_raw_view_reads_only_objects() {
    let mut absent = config_from("{}");
    inject(&mut absent, "litellm_settings", ConfigValue::Null);
    assert!(
        raw::litellm_settings(&absent)
            .expect("null is unset")
            .is_none()
    );
    let mut settings = config_from("{}");
    inject(
        &mut settings,
        "litellm_settings",
        object(vec![("cache", boolean(true))]),
    );
    let loaded = raw::litellm_settings(&settings).expect("objects load");
    assert_eq!(
        loaded.and_then(|object| object.get("cache")),
        Some(&ConfigValue::Bool(true))
    );
    let mut shape = config_from("{}");
    inject(&mut shape, "litellm_settings", list(vec![]));
    let error = raw::litellm_settings(&shape).expect_err("lists fail");
    assert!(matches!(error, RouterBootError::LitellmSettingsShape));
}

#[test]
fn cache_flags_only_accept_true() {
    let enabled = config_object(vec![("cache", boolean(true))]);
    assert!(cache::flag(Some(&enabled), cache::CACHE_KEY));
    let disabled = config_object(vec![("cache", boolean(false))]);
    assert!(!cache::flag(Some(&disabled), cache::CACHE_KEY));
    let text_flag = config_object(vec![("cache", text("true"))]);
    assert!(!cache::flag(Some(&text_flag), cache::CACHE_KEY));
    let number_flag = config_object(vec![("cache", number(1))]);
    assert!(!cache::flag(Some(&number_flag), cache::CACHE_KEY));
    assert!(!cache::flag(None, cache::CACHE_KEY));
    let auth = config_object(vec![("enable_redis_auth_cache", boolean(true))]);
    assert!(cache::flag(Some(&auth), cache::AUTH_CACHE_KEY));
    assert!(!cache::flag(Some(&auth), cache::CACHE_KEY));
}

#[test]
fn cache_false_does_not_initialize_and_ignores_params_shape() {
    let mut config = config_from("{}");
    let settings = object(vec![
        ("cache", boolean(false)),
        ("cache_params", text("not-an-object")),
        ("enable_redis_auth_cache", boolean(true)),
    ]);
    inject(&mut config, "litellm_settings", settings);
    let env = BootEnv::new(environment(&[]));
    let boot = env.boot(&config).expect("a disabled cache boots");
    assert!(boot.runtime.slot.get().is_none());
    assert_eq!(Arc::strong_count(&boot.cache_writes), 1);
    assert!(boot.usage_redis.is_none());
    assert!(env.caches.spend.calls().is_empty());
    assert!(env.caches.config.target.calls().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn router_is_installed_after_cache_with_cache_responses_enabled() {
    let mut config = config_from("{}");
    enable_cache(&mut config, object(vec![("type", text("local"))]));
    let env = BootEnv::new(environment(&[]));
    let cache = env.boot(&config).expect("the local cache boots");
    assert!(cache.runtime.slot.get().is_some());
    assert!(cache.usage_redis.is_none());
    assert!(env.router().is_none());
    env.run(&mut config, &cache).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(router.cache_responses.load(Ordering::Relaxed));
    assert!(router.redis_cache().is_none());
    assert!(router.search_tools.entries().is_empty());
}

#[test]
fn router_installs_with_cache_responses_false_without_a_cache() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(!router.cache_responses.load(Ordering::Relaxed));
    assert!(router.redis_cache().is_none());
    assert!(router.search_tools.entries().is_empty());
}

#[test]
fn failing_deployment_check_stops_before_router_install() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("max_agentic_loops", number(0)),
    ]);
    inject_models(&mut config, vec![model("loops", params)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::BelowMinimum { value: got, .. })
            if *got == 0
    ));
    assert_eq!(
        error.to_string(),
        "litellm_params.max_agentic_loops on model 'loops' must be at least 1, got 0"
    );
    assert!(env.router().is_none());
}

#[test]
fn model_environment_values_resolve_before_deployment_checks() {
    let env = BootEnv::new(environment(&[("MAX_LOOPS", "0")]));
    let mut config = config_from("{}");
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("max_agentic_loops", text("os.environ/MAX_LOOPS")),
    ]);
    inject_models(&mut config, vec![model("loops", params)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::BelowMinimum { value: got, .. })
            if *got == 0
    ));
    assert_eq!(
        error.to_string(),
        "litellm_params.max_agentic_loops on model 'loops' must be at least 1, got 0"
    );
    assert!(env.router().is_none());
}

#[test]
fn complexity_placement_check_stops_startup() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let params = object(vec![
        ("model", text("auto_router/complexity_router")),
        ("tiers", list(vec![text("fast")])),
    ]);
    inject_models(&mut config, vec![model("complexity", params)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::Misplaced { .. })
    ));
    let shown = error.to_string();
    assert!(
        shown.starts_with(
            "model 'complexity': litellm_params sets complexity_router_config settings directly: tiers"
        ),
        "{shown}"
    );
    assert!(env.router().is_none());
}

#[test]
fn access_window_check_stops_startup() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let params = object(vec![("model", text("openai/gpt-4o"))]);
    let info = object(vec![("access_windows", text("nine"))]);
    inject_models(&mut config, vec![model_with_info("windows", params, info)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::AccessWindows { .. })
    ));
    assert!(
        error
            .to_string()
            .contains("model 'windows': invalid model_info.access_windows: : access_windows must be a list of windows")
    );
    assert!(env.router().is_none());
}

#[test]
fn max_agentic_loops_is_checked_before_complexity_placement_and_access_windows() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let params = object(vec![
        ("model", text("auto_router/complexity_router")),
        ("max_agentic_loops", number(0)),
        ("tiers", list(vec![text("fast")])),
    ]);
    let info = object(vec![("access_windows", text("nine"))]);
    inject_models(&mut config, vec![model_with_info("broken", params, info)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::BelowMinimum { value: got, .. })
            if *got == 0
    ));
    assert!(env.router().is_none());
}

#[test]
fn complexity_placement_is_checked_before_access_windows() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let params = object(vec![
        ("model", text("auto_router/complexity_router")),
        ("tiers", list(vec![text("fast")])),
    ]);
    let info = object(vec![("access_windows", text("nine"))]);
    inject_models(&mut config, vec![model_with_info("broken", params, info)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::Misplaced { .. })
    ));
    assert!(env.router().is_none());
}

#[test]
fn capability_limit_is_checked_before_per_model_checks() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    inject_models(
        &mut config,
        vec![heuristic_v2_model("first"), heuristic_v2_model("second")],
    );
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::CapabilityLimits { .. })
    ));
    assert_eq!(error.to_string(), HEURISTIC_LIMIT_MESSAGE);
    assert!(env.router().is_none());
}

#[test]
fn a_single_heuristic_v2_router_fits_the_unlicensed_limit() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    inject_models(&mut config, vec![heuristic_v2_model("only")]);
    let error = run_without_cache(&env, &mut config).expect_err("the loop check still fails");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::BelowMinimum { value: got, .. })
            if *got == 0
    ));
    assert!(env.router().is_none());
}

#[test]
fn pin_complexity_model_id_stamps_raw_and_typed_configs() {
    let source = "model_list:\n  - model_name: typed\n    litellm_params:\n      model: openai/gpt-4o\n      complexity_router_config:\n        classifier_type: heuristic\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config).expect("the pinned router installs");
    let mut router_config = JsonObject::new();
    router_config.insert(
        "classifier_type".to_owned(),
        Json::Text("heuristic".to_owned()),
    );
    let mut params = JsonObject::new();
    params.insert(
        "complexity_router_config".to_owned(),
        Json::Object(router_config),
    );
    params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let expected = generate_model_id("typed", &params);
    assert_eq!(raw_model_id(&config).as_deref(), Some(expected.as_str()));
    assert_eq!(
        config.model_list[0].model_info.id.as_deref(),
        Some(expected.as_str())
    );
    assert!(env.router().is_some());
}

#[test]
fn pin_complexity_model_id_keeps_an_existing_id() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let router_config = object(vec![("classifier_type", text("heuristic"))]);
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("complexity_router_config", router_config),
    ]);
    let info = object(vec![("id", text("existing-id")), ("extra", text("kept"))]);
    inject_models(&mut config, vec![model_with_info("typed", params, info)]);
    run_without_cache(&env, &mut config).expect("the router installs");
    assert_eq!(raw_model_id(&config).as_deref(), Some("existing-id"));
    let raw_info = raw_model_info(&config).expect("the raw model info stays");
    assert_eq!(
        raw_info.get("extra"),
        Some(&ConfigValue::Text("kept".to_owned()))
    );
    assert!(env.router().is_some());
}

#[test]
fn complexity_plugin_refusal_keeps_the_pinned_raw_model_id() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let router_config = object(vec![
        ("classifier_type", text("heuristic")),
        ("plugins", list(vec![text("pkg.Plugin")])),
    ]);
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("complexity_router_config", router_config),
    ]);
    inject_models(&mut config, vec![model("complexity", params)]);
    let error = run_without_cache(&env, &mut config).expect_err("the plugin is refused");
    assert!(matches!(
        &error,
        RouterBootError::RoutingPluginUnsupported { key }
            if *key == "complexity_router_config.plugins"
    ));
    assert!(env.router().is_none());
    let mut plugin_config = JsonObject::new();
    plugin_config.insert(
        "classifier_type".to_owned(),
        Json::Text("heuristic".to_owned()),
    );
    plugin_config.insert(
        "plugins".to_owned(),
        Json::List(vec![Json::Text("pkg.Plugin".to_owned())]),
    );
    let mut expected_params = JsonObject::new();
    expected_params.insert(
        "complexity_router_config".to_owned(),
        Json::Object(plugin_config),
    );
    expected_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    let expected = generate_model_id("complexity", &expected_params);
    assert_eq!(raw_model_id(&config).as_deref(), Some(expected.as_str()));
}

#[test]
fn router_settings_plugins_refuse_startup_naming_key() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let settings = object(vec![("plugins", list(vec![text("pkg.Plugin")]))]);
    inject(&mut config, "router_settings", settings);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::RoutingPluginUnsupported { key }
            if *key == "router_settings.plugins"
    ));
    assert_eq!(
        error.to_string(),
        "no routing plugin support is installed for 'router_settings.plugins'"
    );
    assert!(env.router().is_none());
}

#[test]
fn complexity_router_config_plugins_refuse_startup_naming_key() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let router_config = object(vec![
        ("classifier_type", text("heuristic")),
        ("plugins", list(vec![text("pkg.Plugin")])),
    ]);
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("complexity_router_config", router_config),
    ]);
    inject_models(&mut config, vec![model("simple", params)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::RoutingPluginUnsupported { key }
            if *key == "complexity_router_config.plugins"
    ));
    assert_eq!(
        error.to_string(),
        "no routing plugin support is installed for 'complexity_router_config.plugins'"
    );
    assert!(env.router().is_none());
}

#[test]
fn classifier_plugin_refuses_startup_naming_key() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    let router_config = object(vec![("classifier_plugin", text("pkg.Classifier"))]);
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("complexity_router_config", router_config),
    ]);
    inject_models(&mut config, vec![model("simple", params)]);
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::RoutingPluginUnsupported { key }
            if *key == "complexity_router_config.classifier_plugin"
    ));
    assert_eq!(
        error.to_string(),
        "no routing plugin support is installed for 'complexity_router_config.classifier_plugin'"
    );
    assert!(env.router().is_none());
}

#[test]
fn router_plugin_boundary_shapes_are_allowed() {
    let absent = config_from("{}");
    plugins::refuse_router_settings(&absent).expect("absent settings pass");
    let mut non_object = config_from("{}");
    inject(&mut non_object, "router_settings", text("invalid"));
    plugins::refuse_router_settings(&non_object).expect("non-object settings pass");
    let mut empty = config_from("{}");
    inject(
        &mut empty,
        "router_settings",
        object(vec![("plugins", list(vec![]))]),
    );
    plugins::refuse_router_settings(&empty).expect("an empty plugin list passes");
    let mut null = config_from("{}");
    inject(
        &mut null,
        "router_settings",
        object(vec![("plugins", ConfigValue::Null)]),
    );
    plugins::refuse_router_settings(&null).expect("a null plugin list passes");
    let mut non_list = config_from("{}");
    inject(
        &mut non_list,
        "router_settings",
        object(vec![("plugins", text("pkg.Plugin"))]),
    );
    plugins::refuse_router_settings(&non_list).expect("a non-list plugins value passes");
}

#[test]
fn model_plugin_boundary_shapes_are_allowed() {
    let absent_params = raw::config_to_json_object(&config_object(vec![]));
    plugins::refuse_model(&absent_params).expect("absent params pass");
    let text_params =
        raw::config_to_json_object(&config_object(vec![("litellm_params", text("invalid"))]));
    plugins::refuse_model(&text_params).expect("non-object params pass");
    let text_config = raw::config_to_json_object(&config_object(vec![(
        "litellm_params",
        object(vec![("complexity_router_config", text("invalid"))]),
    )]));
    plugins::refuse_model(&text_config).expect("non-object complexity configs pass");
    let router_config = object(vec![
        ("plugins", list(vec![])),
        ("classifier_plugin", ConfigValue::Null),
    ]);
    let allowed = raw::config_to_json_object(&config_object(vec![(
        "litellm_params",
        object(vec![("complexity_router_config", router_config)]),
    )]));
    plugins::refuse_model(&allowed).expect("empty plugins and a null classifier pass");
}

fn config_with_search_tool() -> Config {
    let mut config = config_from("{}");
    let params = object(vec![
        ("search_provider", text("tavily")),
        ("api_key", text("os.environ/TAVILY_KEY")),
        ("api_base", text("https://search.example")),
        ("timeout", number(5)),
    ]);
    let info = object(vec![("description", text("web search"))]);
    let tool = object(vec![
        ("search_tool_id", text("tool-1")),
        ("search_tool_name", text("web")),
        ("litellm_params", params),
        ("search_tool_info", info),
    ]);
    inject(&mut config, "search_tools", list(vec![tool]));
    config
}

#[test]
fn config_search_tools_reach_the_router_without_a_database() {
    let env = BootEnv::new(environment(&[("TAVILY_KEY", "resolved-key")]));
    let mut config = config_with_search_tool();
    run_without_cache(&env, &mut config).expect("the router installs with configured search tools");
    let router = env.router().expect("the router is installed");
    let entries = router.search_tools.entries();
    assert_eq!(entries.len(), 1);
    let entry = &entries[0];
    assert_eq!(entry.search_tool_id.as_deref(), Some("tool-1"));
    assert_eq!(entry.search_tool_name.as_deref(), Some("web"));
    assert_eq!(
        entry.litellm_params.search_provider.as_deref(),
        Some("tavily")
    );
    assert_eq!(
        entry
            .litellm_params
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("resolved-key")
    );
    assert_eq!(
        entry.litellm_params.api_base.as_deref(),
        Some("https://search.example")
    );
    assert_eq!(
        entry.litellm_params.extra.get("timeout"),
        Some(&Json::Number(Number::from(5_i64)))
    );
    let Some(Json::Object(tool_info)) = &entry.search_tool_info else {
        panic!("search tool info stays an object");
    };
    assert_eq!(
        tool_info.get("description"),
        Some(&Json::Text("web search".to_owned()))
    );
}

#[test]
fn empty_search_tools_leave_the_router_empty() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    inject(&mut config, "search_tools", list(vec![]));
    run_without_cache(&env, &mut config).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(router.search_tools.entries().is_empty());
}

#[test]
fn invalid_search_tools_shape_stops_before_router_install() {
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from("{}");
    inject(&mut config, "search_tools", text("invalid"));
    let error = run_without_cache(&env, &mut config).expect_err("startup stops");
    assert!(matches!(
        &error,
        RouterBootError::SearchTools(SearchToolsError::NotAList { field })
            if *field == "search_tools"
    ));
    assert_eq!(error.to_string(), "search_tools must be a list");
    assert!(env.router().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boot_router_attaches_the_response_cache_usage_redis() {
    let port_guard = refused_port();
    let mut config = config_from("{}");
    enable_cache(&mut config, redis_params(port_guard.address.port(), None));
    let env = BootEnv::new(environment(&[]));
    let cache = env.boot(&config).expect("the cache boots");
    env.run(&mut config, &cache).expect("the router installs");
    let usage = cache
        .usage_redis
        .as_ref()
        .expect("the response cache yielded a usage redis");
    let router = env.router().expect("the router is installed");
    assert!(router.cache_responses.load(Ordering::Relaxed));
    let attached = router
        .redis_cache()
        .expect("the router holds the usage redis");
    assert!(Arc::ptr_eq(&attached, usage));
}

#[tokio::test]
async fn boot_router_attaches_a_startup_usage_redis() {
    let (initial, _initial_refused) = standalone_cache().await;
    let env = BootEnv::new(environment(&[])).with_usage(Arc::clone(&initial));
    let mut config = config_from("{}");
    let cache = env.boot(&config).expect("the disabled cache boots");
    assert!(cache.runtime.slot.get().is_none());
    let usage = cache
        .usage_redis
        .as_ref()
        .expect("the startup usage redis is held");
    assert!(Arc::ptr_eq(usage, &initial));
    env.run(&mut config, &cache).expect("the router installs");
    let router = env.router().expect("the router is installed");
    assert!(!router.cache_responses.load(Ordering::Relaxed));
    let attached = router
        .redis_cache()
        .expect("the router holds the startup usage redis");
    assert!(Arc::ptr_eq(&attached, &initial));
}

#[tokio::test]
async fn existing_router_is_kept_and_still_receives_the_usage_redis() {
    let (captured, _log_guard) = capture_logs();
    let (initial, _initial_refused) = standalone_cache().await;
    let handle = Arc::new(RouterHandle::new(Some(existing_router())));
    let before = handle.get().expect("the handle already holds a router");
    let mut env = BootEnv::new(environment(&[])).with_usage(Arc::clone(&initial));
    env.router = handle;
    let mut config = config_from("{}");
    let cache = env.boot(&config).expect("the disabled cache boots");
    env.run(&mut config, &cache).expect("startup finishes");
    let after = env.router().expect("the existing router stays");
    assert!(Arc::ptr_eq(&before, &after));
    assert!(!after.cache_responses.load(Ordering::Relaxed));
    let attached = after
        .redis_cache()
        .expect("the existing router receives the usage redis");
    assert!(Arc::ptr_eq(&attached, &initial));
    let logs = captured.contents();
    assert!(logs.contains("RouterHandle already holds a router; startup router was not installed"));
    assert!(!logs.contains("router already had a Redis cache attached"));
}

#[tokio::test]
async fn existing_router_keeps_its_own_redis_cache() {
    let (captured, _log_guard) = capture_logs();
    let (first, _first_refused) = standalone_cache().await;
    let (second, _second_refused) = standalone_cache().await;
    let existing = existing_router();
    assert!(existing.attach_redis(Arc::clone(&first)));
    let handle = Arc::new(RouterHandle::new(Some(existing)));
    let mut env = BootEnv::new(environment(&[])).with_usage(Arc::clone(&second));
    env.router = handle;
    let mut config = config_from("{}");
    let cache = env.boot(&config).expect("the disabled cache boots");
    env.run(&mut config, &cache).expect("startup finishes");
    let router = env.router().expect("the existing router stays");
    let attached = router.redis_cache().expect("the router keeps its redis");
    assert!(Arc::ptr_eq(&attached, &first));
    assert!(!Arc::ptr_eq(&attached, &second));
    assert!(
        captured
            .contents()
            .contains("router already had a Redis cache attached")
    );
}

#[test]
fn model_list_shape_errors_stop_startup() {
    let env = BootEnv::new(environment(&[]));
    let mut not_list = config_from("{}");
    inject(&mut not_list, "model_list", text("invalid"));
    let list_error = run_without_cache(&env, &mut not_list).expect_err("startup stops");
    assert!(matches!(list_error, RouterBootError::ModelListShape));
    assert_eq!(list_error.to_string(), "model_list must be a list");
    assert!(env.router().is_none());
    let mut bad_entry = config_from("{}");
    inject(&mut bad_entry, "model_list", list(vec![text("invalid")]));
    let entry_error = run_without_cache(&env, &mut bad_entry).expect_err("startup stops");
    assert!(matches!(
        &entry_error,
        RouterBootError::ModelEntryShape { index: 0 }
    ));
    assert_eq!(entry_error.to_string(), "model_list[0] must be an object");
    assert!(env.router().is_none());
    let mut null_list = config_from("{}");
    inject(&mut null_list, "model_list", ConfigValue::Null);
    run_without_cache(&env, &mut null_list).expect("a null model list is empty");
    assert!(env.router().is_some());
}
