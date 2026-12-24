#![allow(
    clippy::too_many_lines,
    reason = "the non-LLM scenarios build the event loop and credential ports and assert the loaded registry and pass-through state"
)]

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, PoisonError};

use betterlite_auth::agent_registry::AgentRegistryApi as _;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_config::types::Config;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::ConfigValue;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_server_management::python_hooks::PythonHooks;
use betterlite_server_passthrough::pass_through_credentials::{
    CredentialError, PassThroughSecrets, ProviderResolver,
};
use betterlite_vertex::credential_sources::sdk::{CredentialClock, SystemClock};
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::executor::{CredentialExecutor, LoadedCredential};
use betterlite_vertex::token_cache::record::CredentialSnapshot as VertexCredentialSnapshot;
use indexmap::IndexMap;
use tokio::sync::Mutex as AsyncMutex;

use super::super::error::ConfigLoadError;
use super::super::non_llm::{NonLlmInputs, load_non_llm};
use crate::boot_registries::test_support::mcp_registry;
use crate::config_boot::error::ConfigBootError;
use crate::lifespan::router_boot::tests::support::{
    boolean, config_from, environment, inject, list, number, object, text,
};

struct NoCredentials;

impl CredentialExecutor for NoCredentials {
    fn load<'borrow>(
        &'borrow self,
        _credentials: Option<&'borrow ConfiguredCredentials>,
        _project: Option<&'borrow str>,
    ) -> Pin<
        Box<dyn Future<Output = Result<LoadedCredential, CredentialCacheError>> + Send + 'borrow>,
    > {
        Box::pin(async { Err(CredentialCacheError::MissingCredentials) })
    }

    fn refresh<'borrow>(
        &'borrow self,
        _credential: &'borrow VertexCredentialSnapshot,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<VertexCredentialSnapshot, CredentialCacheError>>
                + Send
                + 'borrow,
        >,
    > {
        Box::pin(async {
            Ok(VertexCredentialSnapshot {
                token: None,
                state: None,
                expires_at: None,
                expired: None,
                valid: None,
                quota_project_id: None,
                project_id: None,
            })
        })
    }
}

fn no_provider(_model: &str, _provider: Option<&str>) -> Option<String> {
    None
}

fn inputs(config: &Config, process_env: BTreeMap<String, String>) -> NonLlmInputs<'_> {
    let secrets = PassThroughSecrets {
        environment: Arc::new(AsyncMutex::new(process_env)),
        lookup: Arc::new(SecretLookup::environment_only()),
    };
    let clock: Arc<dyn CredentialClock> = Arc::new(SystemClock);
    let executor: Arc<dyn CredentialExecutor> = Arc::new(NoCredentials);
    let resolver: ProviderResolver = Arc::new(no_provider);
    NonLlmInputs {
        config,
        config_file_path: None,
        clock,
        executor,
        resolve_provider: resolver,
        secrets,
        mcp: mcp_registry(config),
        python_hooks: Arc::new(PythonHooks::new(None)),
    }
}

async fn vertex_error(fields: Vec<(&str, ConfigValue)>) -> ConfigLoadError {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "default_vertex_config", object(fields));
    load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the vertex config is refused")
}

const CREDENTIAL_CONFIG: &str = "model_list: []\ncredential_list:\n  - credential_name: vertex-cred\n    credential_info: {}\n    credential_values:\n      api_key: sk-cred\n      enabled: true\n      attempts: 2\n      nothing: null\n      nested:\n        inner: x\n      items:\n        - a\n";

#[tokio::test]
async fn load_non_llm_returns_a_registry_holding_a_configured_agent() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "agents",
        list(vec![object(vec![
            ("agent_name", text("alpha")),
            ("agent_card_params", object(vec![("model", text("gpt-4o"))])),
        ])]),
    );
    let loaded = load_non_llm(inputs(&config, environment(&[])))
        .await
        .expect("the agent loads");
    let alpha = loaded
        .agents
        .get_agent_by_name("alpha")
        .expect("the configured agent is registered");
    assert_eq!(alpha.agent_name, "alpha");
    assert!(loaded.agents.get_agent_by_name("beta").is_none());
    let router = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(router.credentials.values("any").is_empty());
    drop(router);
}

#[tokio::test]
async fn load_non_llm_accepts_the_agent_list_alias() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "agent_list",
        list(vec![object(vec![
            ("agent_name", text("beta")),
            ("agent_card_params", object(vec![("model", text("gpt-4o"))])),
        ])]),
    );
    let loaded = load_non_llm(inputs(&config, environment(&[])))
        .await
        .expect("the agent list loads");
    let beta = loaded
        .agents
        .get_agent_by_name("beta")
        .expect("the aliased agent is registered");
    assert_eq!(beta.agent_name, "beta");
}

#[tokio::test]
async fn load_non_llm_keeps_credential_values_and_resolves_the_default_vertex_config() {
    let mut config = config_from(CREDENTIAL_CONFIG);
    inject(
        &mut config,
        "default_vertex_config",
        object(vec![
            ("vertex_project", text("os.environ/VERTEX_PROJECT")),
            ("vertex_location", text("us-central1")),
            ("vertex_credentials", text("os.environ/VERTEX_CREDENTIALS")),
        ]),
    );
    let process_env = environment(&[
        ("VERTEX_PROJECT", "my-project"),
        ("VERTEX_CREDENTIALS", "{\"type\":\"service_account\"}"),
    ]);
    let loaded = load_non_llm(inputs(&config, process_env))
        .await
        .expect("the credentials and vertex config load");
    let router = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let values = router.credentials.values("vertex-cred");
    assert_eq!(
        values.get("api_key"),
        Some(&Json::Text("sk-cred".to_owned()))
    );
    assert_eq!(values.get("enabled"), Some(&Json::Bool(true)));
    assert_eq!(values.get("nothing"), Some(&Json::Null));
    assert!(
        matches!(values.get("attempts"), Some(Json::Number(number)) if number.as_i64() == Some(2))
    );
    assert_eq!(
        values.get("nested"),
        Some(&Json::Object(IndexMap::from([(
            "inner".to_owned(),
            Json::Text("x".to_owned())
        )])))
    );
    assert_eq!(
        values.get("items"),
        Some(&Json::List(vec![Json::Text("a".to_owned())]))
    );
    assert!(router.credentials.values("missing").is_empty());
    let vertex = router
        .default_vertex_config
        .clone()
        .expect("the default vertex config is set");
    drop(router);
    assert_eq!(vertex.vertex_project.as_deref(), Some("my-project"));
    assert_eq!(vertex.vertex_location.as_deref(), Some("us-central1"));
    assert_eq!(
        vertex.vertex_credentials,
        Some(Json::Text("{\"type\":\"service_account\"}".to_owned()))
    );
}

#[tokio::test]
async fn load_non_llm_reads_the_vertex_defaults_from_the_environment() {
    let config = config_from("model_list: []\n");
    let process_env = environment(&[
        ("DEFAULT_VERTEXAI_PROJECT", "env-project"),
        ("DEFAULT_VERTEXAI_LOCATION", "europe-west1"),
        (
            "DEFAULT_GOOGLE_APPLICATION_CREDENTIALS",
            "{\"type\":\"authorized_user\"}",
        ),
    ]);
    let loaded = load_non_llm(inputs(&config, process_env))
        .await
        .expect("the environment defaults load");
    let router = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let vertex = router
        .default_vertex_config
        .clone()
        .expect("the environment default vertex config is set");
    assert_eq!(vertex.vertex_project.as_deref(), Some("env-project"));
    assert_eq!(vertex.vertex_location.as_deref(), Some("europe-west1"));
    assert_eq!(
        vertex.vertex_credentials,
        Some(Json::Text("{\"type\":\"authorized_user\"}".to_owned()))
    );
    assert!(router.credentials.values("vertex-cred").is_empty());
    drop(router);
}

#[tokio::test]
async fn a_null_default_vertex_config_uses_the_environment_defaults() {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "default_vertex_config", ConfigValue::Null);
    let loaded = load_non_llm(inputs(
        &config,
        environment(&[("DEFAULT_VERTEXAI_PROJECT", "only-project")]),
    ))
    .await
    .expect("a null config uses the defaults");
    let vertex = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .default_vertex_config
        .clone()
        .expect("a null config sets the default vertex config");
    assert_eq!(vertex.vertex_project.as_deref(), Some("only-project"));
    assert_eq!(vertex.vertex_location, None);
    assert_eq!(vertex.vertex_credentials, None);
}

#[tokio::test]
async fn an_unset_vertex_environment_reference_becomes_null() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "default_vertex_config",
        object(vec![
            (
                "vertex_project",
                text("os.environ/DEFAULT_VERTEXAI_PROJECT"),
            ),
            ("vertex_location", text("us-east1")),
        ]),
    );
    let loaded = load_non_llm(inputs(&config, environment(&[])))
        .await
        .expect("an unset reference resolves to null");
    let vertex = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .default_vertex_config
        .clone()
        .expect("the vertex config is set");
    assert_eq!(vertex.vertex_project, None);
    assert_eq!(vertex.vertex_location.as_deref(), Some("us-east1"));
    assert_eq!(vertex.vertex_credentials, None);
}

#[tokio::test]
async fn an_object_vertex_credentials_value_is_kept_as_a_mapping() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "default_vertex_config",
        object(vec![
            ("vertex_project", ConfigValue::Null),
            (
                "vertex_credentials",
                object(vec![
                    ("type", text("service_account")),
                    ("private_key_id", number(7)),
                ]),
            ),
        ]),
    );
    let loaded = load_non_llm(inputs(&config, environment(&[])))
        .await
        .expect("the object credentials load");
    let vertex = loaded
        .pass_through
        .credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .default_vertex_config
        .clone()
        .expect("the default is set");
    assert_eq!(vertex.vertex_project, None);
    assert_eq!(vertex.vertex_location, None);
    let Some(Json::Object(payload)) = vertex.vertex_credentials else {
        panic!("the object credentials stay a mapping");
    };
    assert_eq!(
        payload.get("type"),
        Some(&Json::Text("service_account".to_owned()))
    );
    assert!(
        matches!(payload.get("private_key_id"), Some(Json::Number(number)) if number.as_i64() == Some(7))
    );
}

#[tokio::test]
async fn a_non_mapping_default_vertex_config_is_refused() {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "default_vertex_config", text("not-a-mapping"));
    let error = load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the vertex config is refused");
    assert!(matches!(&error, ConfigLoadError::ConfigBoot(_)));
    assert_eq!(
        error.to_string(),
        "config field 'default_vertex_config' must be a mapping"
    );
}

#[tokio::test]
async fn an_invalid_default_vertex_config_field_names_the_field() {
    let unknown_error = vertex_error(vec![("unexpected", text("x"))]).await;
    assert!(matches!(
        &unknown_error,
        ConfigLoadError::VertexDefault(source)
            if matches!(source.as_ref(), CredentialError::InvalidConfig { .. })
    ));
    assert_eq!(
        unknown_error.to_string(),
        "invalid pass-through Vertex config field unexpected"
    );
    let project_error = vertex_error(vec![("vertex_project", boolean(true))]).await;
    assert_eq!(
        project_error.to_string(),
        "invalid pass-through Vertex config field vertex_project"
    );
    let location_error = vertex_error(vec![("vertex_location", number(3))]).await;
    assert_eq!(
        location_error.to_string(),
        "invalid pass-through Vertex config field vertex_location"
    );
    let credentials_error = vertex_error(vec![("vertex_credentials", list(vec![text("x")]))]).await;
    assert_eq!(
        credentials_error.to_string(),
        "invalid pass-through Vertex config field vertex_credentials"
    );
}

#[tokio::test]
async fn a_non_list_credential_list_is_refused() {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "credential_list", text("not-a-list"));
    let error = load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the credential list is refused");
    assert!(matches!(&error, ConfigLoadError::ConfigBoot(_)));
    assert_eq!(
        error.to_string(),
        "credential_list is not a list of credential items"
    );
}

#[tokio::test]
async fn a_non_list_agents_value_is_refused() {
    let mut config = config_from("model_list: []\n");
    inject(&mut config, "agents", text("not-a-list"));
    let error = load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the agents value is refused");
    let ConfigLoadError::ConfigBoot(step_source) = error else {
        panic!("the error is the agents step");
    };
    let ConfigBootError::Step {
        step,
        source: cause,
    } = step_source.as_ref()
    else {
        panic!("the error is a config boot step");
    };
    assert_eq!(*step, "agents");
    assert_eq!(
        cause.to_string(),
        "agent_config must be a list of dictionaries"
    );
}

#[tokio::test]
async fn a_configured_worker_registry_is_refused_with_the_premium_message() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "worker_registry",
        object(vec![("workers", text("one"))]),
    );
    let error = load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the worker registry is refused");
    assert!(matches!(
        &error,
        ConfigLoadError::ConfigBoot(source)
            if matches!(source.as_ref(), ConfigBootError::WorkerRegistryNeedsPremium)
    ));
    assert!(
        error
            .to_string()
            .starts_with("Trying to use `worker_registry`"),
        "{error}"
    );
}

#[tokio::test]
async fn a_configured_mcp_tools_value_is_refused_as_not_built() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "mcp_tools",
        list(vec![object(vec![("name", text("one"))])]),
    );
    let error = load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the mcp tools are refused");
    assert_eq!(error.to_string(), "mcp_tools failed");
    let ConfigLoadError::ConfigBoot(step_source) = error else {
        panic!("the error is the mcp tools step");
    };
    let ConfigBootError::Step {
        step,
        source: cause,
    } = step_source.as_ref()
    else {
        panic!("the error is a config boot step");
    };
    assert_eq!(*step, "mcp_tools");
    assert_eq!(
        cause.to_string(),
        "mcp_tools is set in the config, but its support is not built yet"
    );
}

#[tokio::test]
async fn a_configured_mcp_servers_value_is_refused_as_not_built() {
    let mut config = config_from("model_list: []\n");
    inject(
        &mut config,
        "mcp_servers",
        list(vec![object(vec![("server_name", text("one"))])]),
    );
    let error = load_non_llm(inputs(&config, environment(&[])))
        .await
        .err()
        .expect("the mcp servers are refused");
    assert_eq!(error.to_string(), "mcp_servers failed");
}

#[tokio::test]
async fn a_configured_vector_store_registry_loads_into_the_returned_registries() {
    let mut config = config_from("model_list: []\n");
    let params = object(vec![
        ("vector_store_id", text("vs-1")),
        ("custom_llm_provider", text("openai")),
    ]);
    inject(
        &mut config,
        "vector_store_registry",
        list(vec![object(vec![
            ("vector_store_name", text("store")),
            ("litellm_params", params),
        ])]),
    );
    let loaded = load_non_llm(inputs(&config, environment(&[])))
        .await
        .expect("the vector store registry loads");
    let stores = loaded
        .vector_stores
        .stores
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    let registry = stores
        .as_ref()
        .expect("config boot creates the store registry");
    assert_eq!(registry.stores.len(), 1);
    assert_eq!(registry.stores[0].vector_store_id.as_deref(), Some("vs-1"));
    assert_eq!(
        registry.stores[0].vector_store_name.as_deref(),
        Some("store")
    );
    drop(stores);
    let indexes = loaded
        .vector_stores
        .indexes
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    assert!(indexes.is_none());
}
