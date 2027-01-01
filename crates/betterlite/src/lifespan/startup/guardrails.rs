use std::sync::{Arc, Mutex};

use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_guardrails::guardrail_registry::postgres_rows::DatabaseGuardrailRows;
use betterlite_guardrails::guardrail_startup::router_list::RouterGuardrail;
use betterlite_guardrails::guardrail_startup::runtime::GuardrailRuntime;
use betterlite_server::proxy_logging::state::callbacks::add_guardrail_callbacks;
use betterlite_server_guardrails::guardrail_dispatch::classes::GuardrailClasses;
use betterlite_server_ops::policy_runtime::PolicyRuntime;

use super::first::First;
use super::shared::{Resolved, Shared};
use crate::lifespan::LifespanInputs;
use crate::lifespan::config_load::policies::init_policies;
use crate::lifespan::error::LifespanError;
use crate::lifespan::guardrail_boot::{GuardrailBootInputs, boot_guardrails, start_configured};
use crate::lifespan::guardrail_classes::{ClassInputs, build_classes};
use crate::lifespan::router_boot::CacheBoot;

pub(super) struct Guardrails {
    pub(super) runtime: Arc<GuardrailRuntime<DatabaseGuardrailRows>>,
    pub(super) router_list: Vec<RouterGuardrail>,
    pub(super) classes: Arc<GuardrailClasses<DatabaseGuardrailRows>>,
    pub(super) tool_policies: Arc<Mutex<ToolPolicyRegistry>>,
    pub(super) policies: Arc<PolicyRuntime>,
}

#[derive(Clone, Copy)]
pub(super) struct StartupConfig<'boot> {
    pub(super) path: Option<&'boot str>,
    pub(super) resolved: &'boot Resolved,
    pub(super) worker_prompt: bool,
    pub(super) cli_model: Option<&'boot str>,
}

pub(super) async fn load(
    inputs: &LifespanInputs,
    first: &First,
    shared: &Shared,
    startup: StartupConfig<'_>,
    cache: &CacheBoot,
) -> Result<Guardrails, LifespanError> {
    let class_ports = build_classes(ClassInputs {
        config: &inputs.config,
        environment: &inputs.environment,
        chat: &startup.resolved.chat,
        aws: &startup.resolved.aws,
        logging: &shared.proxy_logging,
        secrets: &shared.secrets,
        live_environment: &shared.environment,
        worker_prompt: startup.worker_prompt,
        tool_calls: &shared.tool_calls,
        python_hooks: &inputs.python_hooks,
        mcp: &first.mcp_reads,
    })?;
    let tool_policies = Arc::default();
    let boot = boot_guardrails(GuardrailBootInputs {
        config: &inputs.config,
        class_ports,
        jwt_signer: Arc::clone(&shared.jwt_signer),
        router_present: shared.router.get().is_some(),
        tool_policies: Arc::clone(&tool_policies),
        store_slot: Arc::clone(&first.store_slot),
        reader_slot: Arc::clone(&first.reader_slot),
        availability: Arc::clone(&first.availability),
        usage: Arc::clone(&cache.runtime.usage),
    })?;
    let router_list = start_configured(&boot, &inputs.config.sections.guardrail_params).await?;
    let runtime = boot.runtime;
    let classes = Arc::new(GuardrailClasses::new(Arc::clone(&runtime), boot.store));
    add_guardrail_callbacks(&shared.proxy_logging, classes.callbacks());
    // load_config runs before the database opens. Later database loads update these same registries.
    let policies = init_policies(&inputs.config, Arc::clone(&runtime), None).await?;
    Ok(Guardrails {
        runtime,
        router_list,
        classes,
        tool_policies,
        policies: Arc::new(policies),
    })
}
