use std::collections::BTreeMap;
use std::fs;
use std::sync::Arc;

use betterlite::lifespan::LifespanInputs;
use betterlite::lifespan::ports::RealProxyServe;
use betterlite::proxy_cli::deps::production_parts;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::catalog_source::LOCAL_MODEL_COST_MAP_ENV;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_server_management::python_hooks::PythonHooks;
use secrecy::ExposeSecret as _;
use tempfile::TempDir;

pub(super) const CONFIG: &str = "
general_settings:
  master_key: sk-config-master
  disable_model_info_refresh: true
  use_x_forwarded_for: true
  store_model_in_db: true
model_list:
  - model_name: fast
    litellm_params:
      model: openai/gpt-4o
";

pub(super) fn inputs(
    database: &PostgresFixture,
    directory: &TempDir,
    yaml: &str,
) -> LifespanInputs {
    let path = directory.path().join("config.yaml");
    fs::write(&path, yaml).unwrap();
    let parts = production_parts(Arc::new(RealProxyServe));
    let environment = environment_for(database, path.to_str().unwrap());
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    LifespanInputs {
        config: loader.load(yaml).unwrap(),
        loaded_config_path: None,
        environment,
        host: "127.0.0.1".to_owned(),
        port: 4000,
        output: Box::new(Vec::<u8>::new()),
        stderr: Box::new(Vec::<u8>::new()),
        python_hooks: Arc::new(PythonHooks::new(None)),
        startup_hooks: None,
        semantic_filter: None,
        semantic_filter_router: None,
        stored_secret_counter: None,
        startup: parts.startup.unwrap(),
        shutdown: parts.shutdown.unwrap(),
        serve: parts.serve.unwrap(),
    }
}

fn environment_for(database: &PostgresFixture, path: &str) -> BTreeMap<String, String> {
    let url = database.options.url.expose_secret();
    BTreeMap::from([
        ("CONFIG_FILE_PATH".to_owned(), path.to_owned()),
        ("DATABASE_URL".to_owned(), url.to_owned()),
        (
            "DISABLE_PRISMA_HEALTH_CHECK_ON_STARTUP".to_owned(),
            "true".to_owned(),
        ),
        (LOCAL_MODEL_COST_MAP_ENV.to_owned(), "True".to_owned()),
    ])
}
