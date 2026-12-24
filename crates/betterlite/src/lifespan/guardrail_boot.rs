#![allow(
    clippy::disallowed_types,
    reason = "the rows receive start's shared store slot, which stays empty until the database opens"
)]

mod rows;
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, OnceLock};

use betterlite_config::sections::guardrail_params::Settings as GuardrailSettings;
use betterlite_config::sections::legacy_guardrails::Settings as LegacySettings;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_guardrails::guardrail_registry::build::GuardrailFactories;
use betterlite_guardrails::guardrail_registry::handler::{
    HandlerSettings, InMemoryGuardrailHandler,
};
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_registry::registry::GuardrailRegistry;
use betterlite_guardrails::guardrail_startup::error::StartupError;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_guardrails::guardrail_startup::legacy::{
    LegacyCallbackStarter, start_legacy_guardrails,
};
use betterlite_guardrails::guardrail_startup::router_list::RouterGuardrail;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_guardrails::hook_registry::ports::HookPorts;
use betterlite_guardrails::mcp_jwt_signer_init::JwtSignerSlot;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_guardrails::guardrail_dispatch::classes::ClassStore;
use betterlite_server_guardrails::guardrail_dispatch::ports::{ClassPortInputs, StreamPartsError};
use betterlite_server_guardrails::guardrail_ports::error::GuardrailPortError;
use betterlite_server_guardrails::guardrail_ports::tool_policy::{
    AuthToolNames, StoreToolPolicies,
};
use thiserror::Error;

pub struct GuardrailBootInputs<'inputs> {
    pub config: &'inputs Config,
    pub environment: &'inputs BTreeMap<String, String>,
    pub tool_policies: Arc<Mutex<ToolPolicyRegistry>>,
    pub class_ports: ClassPortInputs,
    pub jwt_signer: Arc<JwtSignerSlot>,
    pub router_present: bool,
    pub store_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub reader_slot: Arc<OnceLock<Arc<PostgresStore>>>,
    pub availability: Arc<Availability>,
    pub usage: Arc<Mutex<Option<Arc<RedisCache>>>>,
}

pub struct GuardrailBoot {
    pub store: Arc<ClassStore>,
    pub runtime: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
}

#[derive(Debug, Error)]
pub enum GuardrailBootError {
    #[error(transparent)]
    Port(#[from] GuardrailPortError),
    #[error(transparent)]
    Startup(#[from] StartupError),
    #[error(transparent)]
    StreamParts(#[from] StreamPartsError),
}

pub fn boot_guardrails(
    inputs: GuardrailBootInputs<'_>,
) -> Result<GuardrailBoot, GuardrailBootError> {
    let stream_parts = super::guardrail_classes::stream_parts()?;
    let hooks = HookPorts {
        secrets: Arc::clone(&inputs.class_ports.secrets),
        environment: Arc::clone(&inputs.class_ports.environment),
        client: inputs.class_ports.client.client.clone(),
        slot: inputs.jwt_signer,
        registered: Arc::default(),
        router_present: inputs.router_present,
    };
    let store = Arc::new(ClassStore::new(
        inputs.class_ports.with_stream_parts(stream_parts),
    ));
    let names = AuthToolNames::new()?;
    let policies = Arc::new(StoreToolPolicies {
        registry: inputs.tool_policies,
    });
    let factories = GuardrailFactories::new(policies, Arc::new(names))
        .with_hooks(hooks)
        .with_classes(Arc::<ClassStore>::clone(&store));
    let settings = HandlerSettings {
        strict_modes: inputs.config.sections.guardrail_modes.strict,
        global_skip_tool_message: inputs
            .config
            .sections
            .guardrail_message_skip
            .skip_tool_message,
    };
    let handler =
        InMemoryGuardrailHandler::new(factories, Box::new(inputs.environment.clone()), settings);
    let publish = rows::publish_change(inputs.usage);
    let rows = DatabaseGuardrailRows::new(
        inputs.store_slot,
        inputs.reader_slot,
        inputs.availability,
        publish,
    );
    let registry = GuardrailRegistry::new(rows);
    let runtime = Arc::new(GuardrailRuntime::new(handler, registry));
    Ok(GuardrailBoot { store, runtime })
}

pub fn start_legacy(
    settings: &LegacySettings,
    starter: &mut dyn LegacyCallbackStarter,
) -> Result<(), GuardrailBootError> {
    start_legacy_guardrails(settings, starter)?;
    Ok(())
}

pub async fn start_configured(
    boot: &GuardrailBoot,
    settings: &GuardrailSettings,
) -> Result<Vec<RouterGuardrail>, GuardrailBootError> {
    let entries = start_from_config(boot.runtime.as_ref(), settings).await?;
    tracing::debug!("Started {} configured guardrail(s)", entries.len());
    Ok(entries)
}
