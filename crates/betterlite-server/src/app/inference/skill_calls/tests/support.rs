use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::schema_identity_history::SCHEMA_UPDATE;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::decisions::Json;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use clap::Parser;
use deadpool_postgres::{Manager, Pool, Runtime};
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::server::chat_setup::chat_executor;
use crate::server::shared_state::shared;
use crate::state::ServerState;

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(super) async fn database() -> (PostgresFixture, Pool) {
    let url = Environment::parse_from(["skill-calls"])
        .url
        .map(SecretString::from);
    let schema = from_utf8(SCHEMA_UPDATE.bytes).unwrap().to_owned();
    let mut task = PostgresFixture::provision_with_statements(url.as_ref(), vec![schema]);
    let fixture = task.resolve().await.unwrap();
    let config = fixture.options.url.expose_secret().parse().unwrap();
    let pool = Pool::builder(Manager::new(config, NoTls))
        .max_size(2)
        .runtime(Runtime::Tokio1)
        .build()
        .unwrap();
    (fixture, pool)
}

pub(super) fn state_for(
    base: &str,
    key: &str,
    database_url: Option<&SecretString>,
) -> Arc<ServerState> {
    let mut environment = BTreeMap::new();
    environment.insert("ANTHROPIC_API_BASE".to_owned(), base.to_owned());
    environment.insert("ANTHROPIC_API_KEY".to_owned(), key.to_owned());
    state_with_env(environment, database_url)
}

pub(super) fn state_with_env(
    environment: BTreeMap<String, String>,
    database_url: Option<&SecretString>,
) -> Arc<ServerState> {
    let mut config = ConfigLoader {
        lookup: environment.clone(),
    }
    .load("model_list: []\n")
    .expect("the config loads");
    if let Some(url) = database_url {
        config.sections.database_urls.config_url = Some(url.clone());
    }
    let executor =
        chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("the executor");
    let shared_state = shared(
        Arc::clone(&executor.bundled_catalog),
        executor.client.clone(),
        environment,
    )
    .expect("the shared state");
    Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared_state),
    ))
}

pub(super) fn logging_state() -> LoggingState {
    let init = LoggingInit {
        model: "skill".to_owned(),
        call_type: "create_skill".to_owned(),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: "call-1".to_owned(),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).expect("the redactor builds");
    let mut context = CorrelationContext::default();
    let setup = CorrelationSetup {
        context: &mut context,
        settings: CorrelationSettings::default(),
    };
    LoggingState::new(
        init,
        setup,
        &redactor,
        || "trace-1".to_owned(),
        || Duration::ZERO,
    )
    .expect("the logging state builds")
}

pub(super) fn arguments(entries: &[(&str, Json)]) -> IndexMap<String, Json> {
    let mut arguments = IndexMap::new();
    for (name, value) in entries {
        arguments.insert((*name).to_owned(), value.clone());
    }
    arguments
}

pub(super) fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

pub(super) fn number(value: i64) -> Json {
    Json::Number(serde_json::Number::from(value))
}

pub(super) fn object(entries: &[(&str, Json)]) -> Json {
    Json::Object(arguments(entries))
}

pub(super) fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    let Json::Object(fields) = value else {
        panic!("the answer is not an object");
    };
    fields
        .get(name)
        .unwrap_or_else(|| panic!("the answer has no {name} field"))
}

pub(super) fn text_field<'value>(value: &'value Json, name: &str) -> &'value str {
    let Json::Text(text) = field(value, name) else {
        panic!("the {name} field is not text");
    };
    text
}

pub(super) fn file_marker(name: &str, content_type: Option<&str>) -> Json {
    let mut marker = IndexMap::new();
    marker.insert("name".to_owned(), text(name));
    marker.insert("blob".to_owned(), number(0));
    if let Some(kind) = content_type {
        marker.insert("content_type".to_owned(), text(kind));
    }
    object(&[("$file", Json::Object(marker))])
}

pub(super) fn caller_metadata(user_id: &str) -> Json {
    let caller = object(&[("user_id", text(user_id))]);
    object(&[("user_api_key_auth", caller)])
}
