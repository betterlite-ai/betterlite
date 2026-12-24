mod tests;

use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::server::inputs::{AuditServiceSlot, ServerInputs, StartupOutputs};
use betterlite_server::state::shared::{SharedConfigSync, SharedGuardrails, SharedModelSync};

use crate::deployment_sync::DeploymentSync;
use crate::lifespan::ports::{ServeAddress, ServeApp};
use crate::lifespan::started::Started;
use crate::lifespan::started::config_sync::ConfigSync;
use crate::lifespan::started::model_sync::ModelSync;

// the server reads the one instance of each value the group made, so every member is a clone of start's Arc
impl From<&ModelSync> for SharedModelSync {
    fn from(group: &ModelSync) -> Self {
        Self {
            deployment_sync: Arc::clone(&group.sync_port),
            auto_router_catalog: Arc::<DeploymentSync>::clone(&group.deployment_sync),
            eviction: Arc::<DeploymentSync>::clone(&group.deployment_sync),
            model_read_through: group.model_read_through.clone(),
            cost_map: Arc::clone(&group.cost_map),
            beta_headers: Arc::clone(&group.beta_headers),
            spend_lock: Arc::clone(&group.spend_leases.manager),
            lock_events: Arc::clone(&group.spend_leases.events),
        }
    }
}

// the overlay state and the object sync stay in Started, since the server crate cannot name this crate's types
impl From<&ConfigSync> for SharedConfigSync {
    fn from(group: &ConfigSync) -> Self {
        Self {
            pass_through: Arc::clone(&group.pass_through),
            config_overlay: Arc::clone(&group.config_overlay),
            runtime_overrides: Arc::clone(&group.runtime_overrides),
            live_config: Arc::clone(&group.live_config),
            cipher: Arc::clone(&group.cipher),
            config_cache: Arc::clone(&group.config_cache),
            config_ttl_seconds: group.config_ttl_seconds,
        }
    }
}

impl Started {
    // the server clones each instance start made, so stop still holds its own after run returns
    #[must_use]
    pub fn outputs(&self) -> StartupOutputs {
        StartupOutputs {
            db: self.database.as_ref().map(|db| Arc::clone(&db.store)),
            redis: self.redis.as_ref().clone(),
            model_sync: SharedModelSync::from(&self.model_sync),
            config_sync: SharedConfigSync::from(&self.config_sync),
            auth_cache: Arc::clone(&self.auth_cache.cache),
            response_cache: Arc::clone(&self.cache.slot),
            cache_reinit: Arc::clone(&self.cache.reinit),
            cache_settings: Arc::clone(&self.cache.settings),
            cache_writes: Arc::clone(&self.cache_writes),
            secrets: Arc::clone(&self.secrets),
            live_secrets: LiveSecrets::from(self),
            plugins: Arc::clone(&self.plugins),
            jwt_signer: Arc::clone(&self.jwt_signer),
            proxy_logging: Arc::clone(&self.proxy_logging),
            guardrails: SharedGuardrails::from(self),
            policies: Arc::clone(&self.policies),
            policy_registry: Arc::clone(&self.policy_registry),
            attachment_registry: Arc::clone(&self.attachment_registry),
            router: Arc::clone(&self.router),
            credentials: Arc::clone(&self.credentials),
            periodic_reloads: Arc::clone(&self.periodic_reloads),
            model_reconcile_lock: self.model_reconcile_lock.clone(),
            gateway_requests: Arc::clone(&self.gateway_requests),
            vantage_loggers: Arc::clone(&self.vantage_loggers),
            spend_producer: Arc::clone(&self.spend_producer),
            failure_alerts: Arc::clone(&self.failure_alerts),
            spend_counter_cache: Arc::clone(&self.spend_counter_cache),
            proxy_config: Arc::clone(&self.proxy_config),
            prompts: Arc::clone(&self.prompts),
            agents: Arc::clone(&self.agents),
            python_hooks: Arc::clone(&self.python_hooks),
            prometheus_registry: Arc::clone(&self.prometheus_registry),
            in_flight: Arc::clone(&self.in_flight),
            shutdown: Arc::clone(&self.shutdown),
            environment: Arc::clone(&self.environment),
            tool_calls: Arc::clone(&self.tool_calls),
            audit: Arc::new(AuditServiceSlot::from(Arc::clone(&self.stop.audit))),
        }
    }
}

// the guardrail runtime, the router list and the class registry start built, handed over as one group
impl From<&Started> for SharedGuardrails {
    fn from(started: &Started) -> Self {
        Self {
            runtime: Arc::clone(&started.guardrail_runtime),
            router_list: Arc::clone(&started.router_guardrails),
            classes: Arc::clone(&started.guardrail_classes),
        }
    }
}

impl ServeApp {
    pub(super) fn inputs(self, address: ServeAddress<'_>) -> ServerInputs {
        ServerInputs {
            config: self.config,
            chat: self.chat,
            host: address.host.to_owned(),
            port: address.port,
            startup: self.startup,
        }
    }
}

// the one live reader every get_secret read goes through: start's lookup over the environment map the overlay writes
impl From<&Started> for LiveSecrets {
    fn from(started: &Started) -> Self {
        Self {
            lookup: Arc::clone(&started.secrets),
            environment: Arc::clone(&started.environment),
        }
    }
}
