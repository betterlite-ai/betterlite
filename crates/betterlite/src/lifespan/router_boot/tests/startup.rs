use std::fs::{create_dir_all, write};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use betterlite_cache::configuration::cache::Backend;
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_env::EnvError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::structured::{REDACTED, SensitiveDataMasker};
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router::io_token_reservations::limits::IoLimits;
use betterlite_router::model_rate_limits::deployment::{ModelLimits, io_limits, model_limits};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server_ops::deployment_checks::DeploymentCheckError;
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use serde_json::Number;

use super::super::RouterBootError;
use super::super::cache;
use super::super::deployment::{Context, Deployment, Resolver};
use super::super::value::ResolvedValue;
use super::HEURISTIC_LIMIT_MESSAGE;
use super::support::{
    AttachCall, BootEnv, config_from, config_object, config_with_lookup, environment, list, object,
    raw_model_id, raw_model_info, refused_port, run_without_cache, text,
};
use crate::config_boot::test_support::{capture_logs, managed_state, secret_lookup};

struct RotatingSecretReader {
    reads: AtomicUsize,
}

impl ManagerSecretReader for RotatingSecretReader {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            if secret_name == PTU_COST_ATTRIBUTION_ENV_VAR {
                return None;
            }
            let value = match self.reads.fetch_add(1, Ordering::Relaxed) {
                0 => "first-credential",
                _ => "second-credential",
            };
            Some(SecretString::from(value))
        })
    }
}

fn rotating_secret_lookup(reader: Arc<RotatingSecretReader>) -> SecretLookup {
    let manager = ManagerState {
        client: SecretManagerClient::Vault(reader),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    };
    secret_lookup(Some(manager))
}

fn assert_team_metadata(spec: &DeploymentSpec, snapshot: &DeploymentCatalog) {
    assert_eq!(
        spec.model_info.get("team_id"),
        Some(&Json::Text("team-a".to_owned()))
    );
    assert_eq!(
        spec.model_info.get("team_public_model_name"),
        Some(&Json::Text("team-private".to_owned()))
    );
    assert_eq!(
        spec.model_info.get("access_groups"),
        Some(&Json::List(vec![Json::Text("group-a".to_owned())]))
    );
    assert!(
        snapshot
            .team_index
            .contains_key(&("team-a".to_owned(), "team-private".to_owned()))
    );
    assert!(snapshot.team_public_model_names().contains("team-private"));
}

fn assert_access_window_info(spec: &DeploymentSpec) {
    let Some(Json::List(windows)) = spec.model_info.get("access_windows") else {
        panic!("access_windows survives installation");
    };
    assert_eq!(windows.len(), 1);
    let Some(Json::Object(window)) = windows.first() else {
        panic!("the access window stays an object");
    };
    assert_eq!(window.get("start"), Some(&Json::Text("09:00".to_owned())));
    assert_eq!(window.get("end"), Some(&Json::Text("17:00".to_owned())));
    assert_eq!(window.get("timezone"), Some(&Json::Text("UTC".to_owned())));
    assert_eq!(
        window.get("team_ids"),
        Some(&Json::List(vec![Json::Text("team-a".to_owned())]))
    );
}

#[tokio::test]
async fn loader_metadata_survives_router_installation() {
    let source = "model_list:\n  - model_name: private-gpt\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      max_input_tokens: 200000\n      max_output_tokens: 64000\n      team_id: team-a\n      team_public_model_name: team-private\n      access_groups:\n        - group-a\n      access_windows:\n        - start: \"09:00\"\n          end: \"17:00\"\n          timezone: UTC\n          team_ids:\n            - team-a\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    let spec = &snapshot.models[0];
    assert_eq!(
        spec.model_info["max_input_tokens"],
        Json::Number(Number::from(200_000_i64))
    );
    assert_eq!(
        spec.model_info["max_output_tokens"],
        Json::Number(Number::from(64_000_i64))
    );
    assert_team_metadata(spec, &snapshot);
    assert_access_window_info(spec);
}

#[tokio::test]
async fn environment_backed_classifier_types_count_toward_capability_limits() {
    let source = "model_list:\n  - model_name: first\n    litellm_params:\n      model: auto_router/complexity_router\n      max_agentic_loops: 1\n      complexity_router_config:\n        classifier_type: os.environ/CLASSIFIER\n  - model_name: second\n    litellm_params:\n      model: auto_router/complexity_router\n      max_agentic_loops: 1\n      complexity_router_config:\n        classifier_type: os.environ/CLASSIFIER\n";
    let env = BootEnv::new(environment(&[("CLASSIFIER", "heuristic_v2")]));
    let mut config = config_with_lookup(source, &[("CLASSIFIER", "heuristic_v2")]);
    let error = run_without_cache(&env, &mut config)
        .await
        .expect_err("two environment-backed heuristic routers stop startup");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::CapabilityLimits { .. })
    ));
    assert_eq!(error.to_string(), HEURISTIC_LIMIT_MESSAGE);
    assert!(env.router().is_none());
}

#[tokio::test]
async fn environment_backed_access_window_validates_and_survives_installation() {
    let source = "model_list:\n  - model_name: env-window\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      access_windows:\n        - start: os.environ/START\n          end: \"17:00\"\n          timezone: UTC\n          team_ids:\n            - team-a\n";
    let env = BootEnv::new(environment(&[("START", "09:00")]));
    let mut config = config_with_lookup(source, &[("START", "09:00")]);
    run_without_cache(&env, &mut config)
        .await
        .expect("the resolved access window validates and installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let Some(Json::List(windows)) = snapshot.models[0].model_info.get("access_windows") else {
        panic!("access_windows survives installation");
    };
    assert_eq!(windows.len(), 1);
    let Some(Json::Object(window)) = windows.first() else {
        panic!("the access window stays an object");
    };
    assert_eq!(window.get("start"), Some(&Json::Text("09:00".to_owned())));
    assert_eq!(window.get("end"), Some(&Json::Text("17:00".to_owned())));
    assert_eq!(window.get("timezone"), Some(&Json::Text("UTC".to_owned())));
}

#[tokio::test]
async fn invalid_environment_backed_access_window_stops_startup() {
    let source = "model_list:\n  - model_name: env-window\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      access_windows:\n        - start: os.environ/START\n          end: \"17:00\"\n          timezone: UTC\n          team_ids:\n            - team-a\n";
    let env = BootEnv::new(environment(&[("START", "nine")]));
    let mut config = config_with_lookup(source, &[("START", "nine")]);
    let error = run_without_cache(&env, &mut config)
        .await
        .expect_err("an invalid resolved start stops startup");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::AccessWindows { .. })
    ));
    assert!(
        error.to_string().contains("must be a time like 09:00"),
        "{error}"
    );
    assert!(env.router().is_none());
}

#[tokio::test]
async fn resolved_model_secret_reaches_the_installed_router() {
    let source = "model_list:\n  - model_name: managed\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/API_KEY\n";
    let env = BootEnv::new(environment(&[("API_KEY", "initial-key")]))
        .with_secrets(secret_lookup(Some(managed_state(Some("managed-key")))));
    let mut config = config_with_lookup(source, &[("API_KEY", "initial-key")]);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let spec = &snapshot.models[0];
    assert_eq!(
        spec.litellm_params.get("api_key"),
        Some(&Json::Text("managed-key".to_owned()))
    );
    assert_ne!(
        spec.litellm_params.get("api_key"),
        Some(&Json::Text("initial-key".to_owned()))
    );
    let mut expected_params = JsonObject::new();
    expected_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    expected_params.insert("api_key".to_owned(), Json::Text("managed-key".to_owned()));
    let expected_id = generate_model_id("managed", &expected_params);
    assert_eq!(spec.model_info.get("id"), Some(&Json::Text(expected_id)));
}

#[tokio::test]
async fn merged_deployment_id_follows_pyyaml_key_order() {
    let source = "model_list:\n  - model_name: base\n    litellm_params: &base\n      api_key: base-key\n      api_base: https://base.example\n      model: openai/gpt-4o\n  - model_name: merged\n    litellm_params:\n      <<: *base\n      api_version: \"2024-01-01\"\n      api_key: own-key\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config)
        .await
        .expect("both deployments install");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 2);
    let mut expected_params = JsonObject::new();
    expected_params.insert("api_key".to_owned(), Json::Text("own-key".to_owned()));
    expected_params.insert(
        "api_base".to_owned(),
        Json::Text("https://base.example".to_owned()),
    );
    expected_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    expected_params.insert(
        "api_version".to_owned(),
        Json::Text("2024-01-01".to_owned()),
    );
    let expected = generate_model_id("merged", &expected_params);
    assert_eq!(
        snapshot.models[1].model_info.get("id"),
        Some(&Json::Text(expected))
    );
}

#[tokio::test]
async fn deployment_ids_follow_the_file_key_order() {
    let source = "model_list:\n  - model_name: ordered\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: literal-key\n  - model_name: ordered\n    litellm_params:\n      api_key: literal-key\n      model: openai/gpt-4o\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config)
        .await
        .expect("both deployments install");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 2);
    let first_params = JsonObject::from_iter([
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
        ("api_key".to_owned(), Json::Text("literal-key".to_owned())),
    ]);
    let second_params = JsonObject::from_iter([
        ("api_key".to_owned(), Json::Text("literal-key".to_owned())),
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
    ]);
    let first_id = generate_model_id("ordered", &first_params);
    let second_id = generate_model_id("ordered", &second_params);
    assert_ne!(first_id, second_id);
    assert_eq!(
        snapshot.models[0].model_info.get("id"),
        Some(&Json::Text(first_id))
    );
    assert_eq!(
        snapshot.models[1].model_info.get("id"),
        Some(&Json::Text(second_id))
    );
}

async fn resolved_secret_deployment() -> Deployment {
    let vars = environment(&[("API_KEY", "env-secret-key")]);
    let secrets = SecretLookup::environment_only();
    let params = object(vec![
        ("model", text("openai/gpt-4o")),
        ("api_key", text("os.environ/API_KEY")),
        ("token", text("literal-token")),
        ("tags", list(vec![text("team-a")])),
        ("token_list", list(vec![text("listed-secret")])),
        (
            "headers",
            object(vec![("Authorization", text("Bearer nested-secret"))]),
        ),
    ]);
    let source_entry = config_object(vec![
        ("model_name", text("secret-model")),
        ("litellm_params", params),
    ]);
    let resolver = Resolver {
        secrets: &secrets,
        references: &vars,
        masker: SensitiveDataMasker::default(),
    };
    let entry = resolver
        .resolve_object(&source_entry, Context::Root)
        .await
        .expect("the model resolves");
    Deployment {
        identity_entry: entry.clone(),
        entry,
        pinned_id: None,
        implicit_id: None,
    }
}

#[tokio::test]
async fn deployment_debug_redacts_model_secrets_until_router_handoff() {
    let deployment = resolved_secret_deployment().await;
    let shown = format!("{deployment:?}");
    assert!(shown.contains(REDACTED), "{shown}");
    assert!(shown.contains("team-a"), "{shown}");
    assert!(!shown.contains("env-secret-key"), "{shown}");
    assert!(!shown.contains("literal-token"), "{shown}");
    assert!(!shown.contains("listed-secret"), "{shown}");
    assert!(!shown.contains("nested-secret"), "{shown}");
    let (handed_off, _generated) = deployment.into_entry();
    assert_eq!(
        handed_off.litellm_params.get("api_key"),
        Some(&Json::Text("env-secret-key".to_owned()))
    );
    assert_eq!(
        handed_off.litellm_params.get("token"),
        Some(&Json::Text("literal-token".to_owned()))
    );
    assert_eq!(
        handed_off.litellm_params.get("token_list"),
        Some(&Json::List(vec![Json::Text("listed-secret".to_owned())]))
    );
    let Some(Json::Object(headers)) = handed_off.litellm_params.get("headers") else {
        panic!("headers stay an object");
    };
    assert_eq!(
        headers.get("Authorization"),
        Some(&Json::Text("Bearer nested-secret".to_owned()))
    );
}

#[tokio::test]
async fn access_windows_use_the_supplied_time_zone_database() {
    let source = "model_list:\n  - model_name: windowed\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      access_windows:\n        - start: \"09:00\"\n          end: \"17:00\"\n          timezone: UTC\n          team_ids:\n            - team-a\n";
    let env = BootEnv::new(environment(&[])).with_timezones(TimeZoneDatabase::none());
    let mut config = config_from(source);
    let error = run_without_cache(&env, &mut config)
        .await
        .expect_err("a missing time zone database stops startup");
    assert!(matches!(
        &error,
        RouterBootError::Deployment(DeploymentCheckError::AccessWindows { .. })
    ));
    assert!(
        error.to_string().contains("unknown IANA timezone 'UTC'"),
        "{error}"
    );
    assert!(env.router().is_none());
    let working_env = BootEnv::new(environment(&[]));
    let mut working_config = config_from(source);
    run_without_cache(&working_env, &mut working_config)
        .await
        .expect("the supplied database validates the window");
    assert!(working_env.router().is_some());
}

#[tokio::test]
async fn router_build_uses_the_injected_zone_database() {
    let root = tempfile::tempdir().unwrap();
    let zone_file = root.path().join("Test").join("Olympus");
    create_dir_all(zone_file.parent().unwrap()).unwrap();
    let (_, tzif) = jiff_tzdb::get("Asia/Tokyo").unwrap();
    write(&zone_file, tzif).unwrap();
    let zones = TimeZoneDatabase::from_dir(root.path()).unwrap();
    let source = "model_list:\n  - model_name: injected\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      access_windows:\n        - start: \"09:00\"\n          end: \"17:00\"\n          timezone: Test/Olympus\n          team_ids:\n            - team-a\n";
    let env = BootEnv::new(environment(&[])).with_timezones(zones);
    let mut config = config_from(source);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    assert_eq!(snapshot.models[0].model_name, "injected");
}

#[tokio::test]
async fn cache_options_convert_environment_backed_numbers_and_keep_text() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[("TTL", "90"), ("FLUSH", "10"), ("PASSWORD", "cache-secret")]);
    let entries = config_object(vec![
        ("type", text("redis")),
        ("ttl", text("os.environ/TTL")),
        ("default_in_memory_ttl", text("os.environ/TTL")),
        ("default_in_redis_ttl", text("os.environ/TTL")),
        ("default_redis_ttl", text("os.environ/TTL")),
        ("redis_flush_size", text("os.environ/FLUSH")),
        ("password", text("os.environ/PASSWORD")),
    ]);
    let params = cache::resolve_cache_entries(&entries, &secrets, &vars)
        .await
        .expect("the cache options resolve")
        .into_params();
    let expected_seconds = Json::Number(Number::from_f64(90.0_f64).expect("finite"));
    assert_eq!(params.get("ttl"), Some(&expected_seconds));
    assert_eq!(params.get("default_in_memory_ttl"), Some(&expected_seconds));
    assert_eq!(params.get("default_in_redis_ttl"), Some(&expected_seconds));
    assert_eq!(params.get("default_redis_ttl"), Some(&expected_seconds));
    let Some(Json::Number(flush_size)) = params.get("redis_flush_size") else {
        panic!("redis_flush_size converts to a number");
    };
    assert_eq!(flush_size.as_u64(), Some(10_u64));
    assert_eq!(
        params.get("password"),
        Some(&Json::Text("cache-secret".to_owned()))
    );
    assert_eq!(params.get("type"), Some(&Json::Text("redis".to_owned())));
}

#[tokio::test]
async fn invalid_environment_backed_cache_numbers_stop_startup() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[("TTL", "slow")]);
    let entries = config_object(vec![("default_redis_ttl", text("os.environ/TTL"))]);
    let error = cache::resolve_cache_entries(&entries, &secrets, &vars)
        .await
        .expect_err("an invalid ttl fails");
    assert!(matches!(
        &error,
        RouterBootError::Environment(EnvError::Number { name }) if name == "TTL"
    ));
    assert_eq!(
        error.to_string(),
        "environment variable TTL must be a number"
    );
    let flush_vars = environment(&[("FLUSH", "many")]);
    let flush_entries = config_object(vec![("redis_flush_size", text("os.environ/FLUSH"))]);
    let flush_error = cache::resolve_cache_entries(&flush_entries, &secrets, &flush_vars)
        .await
        .expect_err("an invalid flush size fails");
    assert!(matches!(
        &flush_error,
        RouterBootError::Environment(EnvError::Number { name }) if name == "FLUSH"
    ));
    let infinite_vars = environment(&[("TTL", "1e999")]);
    let infinite_entries = config_object(vec![("default_redis_ttl", text("os.environ/TTL"))]);
    let infinite_error = cache::resolve_cache_entries(&infinite_entries, &secrets, &infinite_vars)
        .await
        .expect_err("a non-finite ttl fails");
    assert!(matches!(
        &infinite_error,
        RouterBootError::Environment(EnvError::Number { name }) if name == "TTL"
    ));
    let bool_vars = environment(&[("TTL", "true")]);
    let bool_error = cache::resolve_cache_entries(&infinite_entries, &secrets, &bool_vars)
        .await
        .expect_err("a boolean ttl fails");
    assert!(matches!(
        &bool_error,
        RouterBootError::Environment(EnvError::Number { name }) if name == "TTL"
    ));
}

#[tokio::test]
async fn scalar_list_members_stay_literal_in_the_installed_deployment() {
    let source = "model_list:\n  - model_name: tagged\n    litellm_params:\n      model: openai/gpt-4o\n      tags:\n        - literal-tag\n        - os.environ/TEAM_TAG\n      tag_regex:\n        - os.environ/PATTERN\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config)
        .await
        .expect("the deployment installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    let spec = &snapshot.models[0];
    assert_eq!(
        spec.litellm_params["tags"],
        Json::List(vec![
            Json::Text("literal-tag".to_owned()),
            Json::Text("os.environ/TEAM_TAG".to_owned()),
        ])
    );
    assert_eq!(
        spec.litellm_params["tag_regex"],
        Json::List(vec![Json::Text("os.environ/PATTERN".to_owned())])
    );
}

fn assert_numeric_params(params: &JsonObject) {
    assert_eq!(params["rpm"], Json::Number(Number::from(60_u32)));
    assert_eq!(params["tpm"], Json::Number(Number::from(9000_u32)));
    assert_eq!(params["weight"], Json::Number(Number::from(2_u32)));
    assert_eq!(params["max_retries"], Json::Number(Number::from(3_u32)));
    assert_eq!(
        params["timeout"],
        Json::Number(Number::from_f64(30.5_f64).expect("finite"))
    );
    assert_eq!(
        params["stream_timeout"],
        Json::Number(Number::from_f64(12.5_f64).expect("finite"))
    );
}

#[test]
fn numeric_conversion_reuses_non_numeric_parameter_storage() {
    let source = config_object(vec![(
        "litellm_params",
        object(vec![("headers", object(vec![])), ("rpm", text("60"))]),
    )]);
    let headers = vec![(
        "Authorization".to_owned(),
        ResolvedValue::Secret(SecretString::from("credential")),
    )];
    let original = headers.as_ptr();
    let mut resolved = ResolvedValue::Object(vec![(
        "litellm_params".to_owned(),
        ResolvedValue::Object(vec![
            ("headers".to_owned(), ResolvedValue::Object(headers)),
            ("rpm".to_owned(), ResolvedValue::Text("60".to_owned())),
        ]),
    )]);
    Resolver::convert_numeric_params(&source, &mut resolved).expect("the rate limit converts");
    let ResolvedValue::Object(fields) = resolved else {
        panic!("the deployment stays an object");
    };
    let ResolvedValue::Object(params) = &fields[0].1 else {
        panic!("the parameters stay an object");
    };
    let ResolvedValue::Object(retained) = &params[0].1 else {
        panic!("the headers stay an object");
    };
    assert_eq!(retained.as_ptr(), original);
    assert!(matches!(&params[1].1, ResolvedValue::Number(rate) if rate.as_u64() == Some(60)));
}

#[tokio::test]
async fn environment_backed_numeric_deployment_params_reach_rate_limits() {
    let source = "model_list:\n  - model_name: numeric\n    litellm_params:\n      model: openai/gpt-4o\n      timeout: os.environ/TIMEOUT\n      stream_timeout: os.environ/STREAM_TIMEOUT\n      max_retries: os.environ/RETRIES\n      rpm: os.environ/RPM\n      tpm: os.environ/TPM\n      weight: os.environ/WEIGHT\n";
    let pairs = [
        ("TIMEOUT", "30.5"),
        ("STREAM_TIMEOUT", "12.5"),
        ("RETRIES", "3"),
        ("RPM", "60"),
        ("TPM", "9000"),
        ("WEIGHT", "2"),
    ];
    let env = BootEnv::new(environment(&pairs));
    let mut config = config_with_lookup(source, &pairs);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models.len(), 1);
    let spec = &snapshot.models[0];
    assert_numeric_params(&spec.litellm_params);
    assert_eq!(
        model_limits(spec).expect("the limits parse"),
        ModelLimits {
            tpm: Some(9000),
            rpm: Some(60),
        }
    );
}

#[tokio::test]
async fn environment_backed_io_limits_reach_the_installed_deployment() {
    let source = "model_list:\n  - model_name: io-limits\n    litellm_params:\n      model: openai/gpt-4o\n      itpm: os.environ/ITPM\n      otpm: os.environ/OTPM\n";
    let pairs = [("ITPM", "250"), ("OTPM", "500")];
    let env = BootEnv::new(environment(&pairs));
    let mut config = config_with_lookup(source, &pairs);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let deployment = snapshot.models.first().expect("the model is installed");
    assert_eq!(
        deployment.litellm_params["itpm"],
        Json::Number(Number::from(250_i64))
    );
    assert_eq!(
        deployment.litellm_params["otpm"],
        Json::Number(Number::from(500_i64))
    );
    assert_eq!(
        io_limits(deployment).expect("the io limits parse"),
        IoLimits {
            itpm: Some(250),
            otpm: Some(500),
        }
    );
}

#[tokio::test]
async fn implicit_deployment_id_matches_reconciliation_before_numeric_conversion() {
    let source = "model_list:\n  - model_name: timeout-model\n    litellm_params:\n      model: openai/gpt-4o\n      timeout: os.environ/TIMEOUT\n";
    let vars = [("TIMEOUT", "30")];
    let env = BootEnv::new(environment(&vars));
    let mut config = config_with_lookup(source, &vars);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let deployment = snapshot.models.first().expect("the model is installed");
    let mut resolved_params = JsonObject::new();
    resolved_params.insert("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()));
    resolved_params.insert("timeout".to_owned(), Json::Text("30".to_owned()));
    let reconciliation_id = generate_model_id("timeout-model", &resolved_params);
    assert_eq!(
        deployment.model_info.get("id"),
        Some(&Json::Text(reconciliation_id))
    );
    assert_eq!(
        deployment.litellm_params.get("timeout"),
        Some(&Json::Number(Number::from_f64(30.0_f64).expect("finite")))
    );
}

#[tokio::test]
async fn complexity_deployment_id_uses_resolved_params_before_numeric_conversion() {
    let source = "model_list:\n  - model_name: timeout-complexity\n    litellm_params:\n      model: auto_router/complexity_router\n      timeout: os.environ/TIMEOUT\n      complexity_router_config:\n        classifier_type: heuristic\n";
    let env = BootEnv::new(environment(&[("TIMEOUT", "30")]));
    let mut config = config_with_lookup(source, &[("TIMEOUT", "30")]);
    run_without_cache(&env, &mut config)
        .await
        .expect("the complexity router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let installed = &snapshot.models[0];
    let mut complexity = JsonObject::new();
    complexity.insert(
        "classifier_type".to_owned(),
        Json::Text("heuristic".to_owned()),
    );
    let mut params = JsonObject::new();
    params.insert(
        "model".to_owned(),
        Json::Text("auto_router/complexity_router".to_owned()),
    );
    params.insert("timeout".to_owned(), Json::Text("30".to_owned()));
    params.insert(
        "complexity_router_config".to_owned(),
        Json::Object(complexity),
    );
    let expected = generate_model_id("timeout-complexity", &params);
    assert_eq!(raw_model_id(&config).as_deref(), Some(expected.as_str()));
    assert_eq!(installed.model_info.get("id"), Some(&Json::Text(expected)));
    assert_eq!(
        installed.litellm_params["timeout"],
        Json::Number(Number::from_f64(30.0_f64).expect("finite"))
    );
}

#[tokio::test]
async fn loader_preserves_numeric_model_info_id_as_decimal_text_in_router() {
    let source = "model_list:\n  - model_name: numbered-id\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: 7\n";
    let env = BootEnv::new(environment(&[]));
    let mut config = config_from(source);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(
        snapshot.models[0].model_info.get("id"),
        Some(&Json::Text("7".to_owned()))
    );
    assert_eq!(
        raw_model_info(&config).and_then(|info| info.get("id")),
        Some(&ConfigValue::Number(Number::from(7_i64)))
    );
}

#[tokio::test]
async fn ordinary_deployment_keeps_its_configured_id_reference() {
    let source = "model_list:\n  - model_name: public\n    litellm_params:\n      model: openai/gpt-4o\n    model_info:\n      id: os.environ/DEPLOYMENT_ID\n";
    let vars = [("DEPLOYMENT_ID", "configured-id")];
    let env = BootEnv::new(environment(&vars));
    let mut config = config_with_lookup(source, &vars);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    assert_eq!(snapshot.models[0].id(), Some("configured-id"));
    assert_eq!(
        raw_model_id(&config).as_deref(),
        Some("os.environ/DEPLOYMENT_ID")
    );
}

#[tokio::test]
async fn loader_resolves_environment_backed_model_name_before_implicit_id() {
    let source = "model_list:\n  - model_name: os.environ/GROUP\n    litellm_params:\n      model: openai/gpt-4o\n";
    let env = BootEnv::new(environment(&[("GROUP", "public")]));
    let mut config = config_with_lookup(source, &[("GROUP", "public")]);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let installed = &snapshot.models[0];
    let params =
        JsonObject::from_iter([("model".to_owned(), Json::Text("openai/gpt-4o".to_owned()))]);
    let expected = generate_model_id("public", &params);
    assert_eq!(installed.model_name, "public");
    assert_eq!(installed.id(), Some(expected.as_str()));
    assert_eq!(raw_model_id(&config), None);
}

#[tokio::test]
async fn deployment_uses_one_managed_secret_read_for_identity_and_installation() {
    let source = "model_list:\n  - model_name: managed\n    litellm_params:\n      model: openai/gpt-4o\n      api_key: os.environ/API_KEY\n";
    let reader = Arc::new(RotatingSecretReader {
        reads: AtomicUsize::new(0),
    });
    let env =
        BootEnv::new(environment(&[])).with_secrets(rotating_secret_lookup(Arc::clone(&reader)));
    let mut config = config_with_lookup(source, &[("API_KEY", "loader-credential")]);
    run_without_cache(&env, &mut config)
        .await
        .expect("the router installs");
    let router = env.router().expect("the router is installed");
    let snapshot = router.catalog_snapshot();
    let installed = &snapshot.models[0];
    assert_eq!(reader.reads.load(Ordering::Relaxed), 1);
    assert_eq!(
        installed.litellm_params["api_key"],
        Json::Text("first-credential".to_owned())
    );
    let params = JsonObject::from_iter([
        ("model".to_owned(), Json::Text("openai/gpt-4o".to_owned())),
        (
            "api_key".to_owned(),
            Json::Text("first-credential".to_owned()),
        ),
    ]);
    assert_eq!(
        installed.model_info.get("id"),
        Some(&Json::Text(generate_model_id("managed", &params)))
    );
}

fn assert_cache_params_preserve_resolved_tokens(params: &JsonObject) {
    assert_eq!(
        params["azure_redis_ad_token"],
        Json::Text("azure-cache-token".to_owned())
    );
    assert_eq!(
        params["s3_aws_session_token"],
        Json::Text("s3-session-token".to_owned())
    );
    assert_eq!(
        params["s3_aws_secret_access_key"],
        Json::Text("literal-s3-secret".to_owned())
    );
    assert_eq!(
        params["url"],
        Json::Text("redis://cache-user:cache-pass@redis.example:6379/0".to_owned())
    );
    assert_eq!(params["type"], Json::Text("redis".to_owned()));
}

#[tokio::test]
async fn cache_entries_redact_tokens_until_the_cache_params_handoff() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[
        ("AZURE_TOKEN", "azure-cache-token"),
        ("S3_TOKEN", "s3-session-token"),
        (
            "REDIS_URL",
            "redis://cache-user:cache-pass@redis.example:6379/0",
        ),
    ]);
    let entries = config_object(vec![
        ("type", text("redis")),
        ("url", text("os.environ/REDIS_URL")),
        ("azure_redis_ad_token", text("os.environ/AZURE_TOKEN")),
        ("s3_aws_session_token", text("os.environ/S3_TOKEN")),
        ("s3_aws_secret_access_key", text("literal-s3-secret")),
    ]);
    let resolved = cache::resolve_cache_entries(&entries, &secrets, &vars)
        .await
        .expect("the cache options resolve");
    let shown = format!("{resolved:?}");
    assert!(shown.contains("ResolvedCacheEntries"), "{shown}");
    assert!(shown.contains(REDACTED), "{shown}");
    assert!(!shown.contains("azure-cache-token"), "{shown}");
    assert!(!shown.contains("s3-session-token"), "{shown}");
    assert!(!shown.contains("literal-s3-secret"), "{shown}");
    assert!(!shown.contains("cache-user"), "{shown}");
    assert!(!shown.contains("cache-pass"), "{shown}");
    let params = resolved.into_params();
    assert_cache_params_preserve_resolved_tokens(&params);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_applies_environment_backed_redis_ttl() {
    let port_guard = refused_port();
    let source = format!(
        "litellm_settings:\n  cache: true\n  cache_params:\n    type: redis\n    url: redis://127.0.0.1:{}\n    default_redis_ttl: os.environ/TTL\n",
        port_guard.address.port()
    );
    let config = config_with_lookup(&source, &[("TTL", "90")]);
    let env = BootEnv::new(environment(&[("TTL", "90")]));
    let boot = env
        .boot(&config)
        .await
        .expect("the cache boots with an environment-backed ttl");
    assert!(boot.usage_redis.is_some());
    assert_eq!(
        env.caches.spend.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(90.0_f64),
        }]
    );
    assert_eq!(
        env.caches.cli.calls(),
        vec![AttachCall::Attached {
            default_ttl: Some(600.0_f64),
        }]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_logs_omit_environment_redis_password() {
    let (captured, _log_guard) = capture_logs();
    let port_guard = refused_port();
    let port = port_guard.address.port().to_string();
    let config = config_from("litellm_settings:\n  cache: true\n");
    let env = BootEnv::new(environment(&[
        ("REDIS_HOST", "127.0.0.1"),
        ("REDIS_PORT", port.as_str()),
        ("REDIS_PASSWORD", "env-cache-secret"),
    ]));
    let _boot = env
        .boot(&config)
        .await
        .expect("the cache boots from the environment defaults");
    let logs = captured.contents();
    assert!(!logs.contains("env-cache-secret"), "{logs}");
    assert!(logs.contains("Set Cache on LiteLLM Proxy"), "{logs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_logs_omit_configured_redis_password() {
    let (captured, _log_guard) = capture_logs();
    let port_guard = refused_port();
    let source = format!(
        "litellm_settings:\n  cache: true\n  cache_params:\n    type: redis\n    url: redis://127.0.0.1:{}\n    password: os.environ/REDIS_PASSWORD\n",
        port_guard.address.port()
    );
    let config = config_with_lookup(&source, &[("REDIS_PASSWORD", "configured-cache-secret")]);
    let env = BootEnv::new(environment(&[(
        "REDIS_PASSWORD",
        "configured-cache-secret",
    )]));
    let _boot = env.boot(&config).await.expect("the cache boots");
    let logs = captured.contents();
    assert!(!logs.contains("configured-cache-secret"), "{logs}");
    assert!(logs.contains("Set Cache on LiteLLM Proxy"), "{logs}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn boot_cache_reads_redis_names_through_live_secrets() {
    let port_guard = refused_port();
    let port = port_guard.address.port().to_string();
    let config =
        config_from("litellm_settings:\n  cache: true\n  cache_params:\n    type: redis\n");
    let env = BootEnv::new(environment(&[]));
    env.live_secrets
        .environment
        .lock()
        .await
        .extend(environment(&[
            ("REDIS_HOST", "127.0.0.1"),
            ("REDIS_PORT", port.as_str()),
        ]));
    let boot = env
        .boot(&config)
        .await
        .expect("the cache boots over the live secrets");
    let slot = boot.runtime.slot.get().expect("the response cache is set");
    assert!(matches!(&slot.backend, Backend::Redis(_)));
    assert!(boot.usage_redis.is_some());
}

#[tokio::test]
async fn cache_semantic_environment_options() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[
        ("VECTOR", "13"),
        ("LIMIT", "-1"),
        ("SCORE", "0.8"),
        ("TLS", "true"),
    ]);
    let entries = config_object(vec![
        (
            "semantic_cache_embedding_max_input_tokens",
            text("os.environ/LIMIT"),
        ),
        (
            "qdrant_semantic_cache_vector_size",
            text("os.environ/VECTOR"),
        ),
        ("similarity_threshold", text("os.environ/SCORE")),
        ("semantic_cache_embedding_timeout", text("os.environ/SCORE")),
        ("ssl", text("os.environ/TLS")),
    ]);
    let params = cache::resolve_cache_entries(&entries, &secrets, &vars)
        .await
        .unwrap()
        .into_params();
    let score = Json::Number(Number::from_f64(0.8_f64).unwrap());
    assert_eq!(params["semantic_cache_embedding_timeout"], score);
    assert_eq!(params["similarity_threshold"], score);
    assert_eq!(
        params["semantic_cache_embedding_max_input_tokens"],
        Json::Number(Number::from(-1_i64))
    );
    assert_eq!(
        params["qdrant_semantic_cache_vector_size"],
        Json::Number(Number::from(13_u32))
    );
    assert_eq!(params["ssl"], Json::Bool(true));
}

#[tokio::test]
async fn semantic_credentials_are_redacted_before_handoff() {
    let secrets = SecretLookup::environment_only();
    let vars = environment(&[("URL", "redis://user:hidden@cache:6379")]);
    let entries = config_object(vec![
        ("type", text("redis-semantic")),
        ("redis_url", text("os.environ/URL")),
        ("qdrant_api_key", text("private-qdrant-key")),
    ]);
    let resolved = cache::resolve_cache_entries(&entries, &secrets, &vars)
        .await
        .unwrap();
    let debug = format!("{resolved:?}");
    assert!(!debug.contains("hidden"));
    assert!(!debug.contains("private-qdrant-key"));
    assert!(debug.contains("redis-semantic"));
    let params = resolved.into_params();
    assert_eq!(
        params["redis_url"],
        Json::Text("redis://user:hidden@cache:6379".to_owned())
    );
    assert_eq!(
        params["qdrant_api_key"],
        Json::Text("private-qdrant-key".to_owned())
    );
}
