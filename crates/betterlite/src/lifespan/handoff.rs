mod tests;

use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server::server::inputs::{AuditServiceSlot, ServerInputs, StartupOutputs};
use betterlite_server::server::listener::ListenerOptions;
use betterlite_server::state::shared::{SharedGuardrails, SharedModelSync};

use crate::db_object_sync::DbObjectSync;
use crate::db_object_sync::search_tools::listing::ProxyConfigSearchTools;
use crate::deployment_sync::DeploymentSync;
use crate::lifespan::ports::{ServeAddress, ServeApp};
use crate::lifespan::started::Started;

// the server reads the one instance of each value the group made, so every member is a clone of start's Arc
impl From<&Started> for SharedModelSync {
    fn from(started: &Started) -> Self {
        let group = &started.model_sync;
        Self {
            deployment_sync: Arc::clone(&group.sync_port),
            auto_router_catalog: Arc::<DeploymentSync>::clone(&group.deployment_sync),
            eviction: Arc::<DeploymentSync>::clone(&group.deployment_sync),
            model_read_through: group.model_read_through.clone(),
            cost_map: Arc::clone(&group.cost_map),
            beta_headers: Arc::clone(&group.beta_headers),
            catalog_reload: Arc::clone(&group.catalog_reload),
            reload_config: started.config_sync.reload_config.clone(),
            spend_lock: Arc::clone(&group.spend_leases.manager),
            lock_events: Arc::clone(&group.spend_leases.events),
            search_tools: Arc::new(ProxyConfigSearchTools {
                overlay: Arc::clone(&started.config_sync.shared.config_overlay),
                secrets: Arc::clone(&started.secrets),
                environment: Arc::clone(&started.environment),
            }),
            search_refresh: Arc::<DbObjectSync>::clone(&started.config_sync.object_sync),
        }
    }
}

// the server reads the guardrail values start loaded, each a clone of start's Arc
impl From<&Started> for SharedGuardrails {
    fn from(started: &Started) -> Self {
        Self {
            runtime: Arc::clone(&started.guardrail_runtime),
            router_list: Arc::clone(&started.router_guardrails),
            classes: Arc::clone(&started.guardrail_classes),
        }
    }
}

impl Started {
    // the server clones each instance start made, so stop still holds its own after run returns
    #[must_use]
    #[expect(clippy::too_many_lines, reason = "one line per StartupOutputs field")]
    pub fn outputs(&self) -> StartupOutputs {
        StartupOutputs {
            db: self.database.as_ref().map(|db| Arc::clone(&db.store)),
            db_reconnect: self.database.as_ref().and_then(|db| db.reconnect.clone()),
            routed_db: self.database.as_ref().map(RoutedStores::from),
            redis: self.redis.as_ref().clone(),
            model_sync: SharedModelSync::from(self),
            config_sync: self.config_sync.shared.clone(),
            cli: self.cli.clone(),
            auth_cache: Arc::clone(&self.auth_cache.cache),
            cache: self.cache.clone(),
            cache_writes: Arc::clone(&self.cache_writes),
            legacy_providers: Arc::clone(&self.legacy_providers),
            live_secrets: LiveSecrets::from(self),
            plugins: Arc::clone(&self.plugins),
            jwt_signer: Arc::clone(&self.jwt_signer),
            proxy_logging: Arc::clone(&self.proxy_logging),
            callbacks: Arc::clone(&self.callbacks),
            trace_receiver: self.trace_receiver.clone(),
            guardrails: SharedGuardrails::from(self),
            policies: Arc::clone(&self.policies),
            router: Arc::clone(&self.router),
            strategies: Arc::clone(&self.strategies),
            credentials: Arc::clone(&self.credentials),
            periodic_reloads: Arc::clone(&self.periodic_reloads),
            model_reconcile_lock: self.model_reconcile_lock.clone(),
            gateway_requests: Arc::clone(&self.gateway_requests),
            vantage_loggers: Arc::clone(&self.vantage_loggers),
            spend_producer: Arc::clone(&self.spend_producer),
            roi: Arc::clone(&self.roi),
            spend_runtime: Arc::clone(&self.spend_runtime),
            failure_alerts: Arc::clone(&self.failure_alerts),
            spend_counter_cache: Arc::clone(&self.spend_counter_cache),
            proxy_config: Arc::clone(&self.proxy_config),
            prompts: Arc::clone(&self.prompts),
            agents: Arc::clone(&self.agents),
            mcp_registry: Arc::clone(&self.mcp_registry),
            vector_stores: Arc::clone(&self.vector_stores),
            python_hooks: Arc::clone(&self.python_hooks),
            prometheus_registry: Arc::clone(&self.prometheus_registry),
            in_flight: Arc::clone(&self.in_flight),
            shutdown: Arc::clone(&self.shutdown),
            tool_calls: Arc::clone(&self.tool_calls),
            audit: Arc::new(AuditServiceSlot::from(Arc::clone(&self.stop.audit))),
            spend_logs_row_count: Arc::clone(&self.spend_logs_row_count),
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
            listener: ListenerOptions::default(),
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
