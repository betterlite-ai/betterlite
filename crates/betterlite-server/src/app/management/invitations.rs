mod completion;
mod failure;
mod stream;

use std::sync::Arc;

use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_openai::text_completion_execution::catalog::CompletionCatalog;

use self::completion::ScheduledChat;
use self::failure::FailureHook;
use crate::invitation_routes::state::{
    AdminScope, InvitationDatabase, QueueRouteState, QueueRouter,
};
use crate::invitation_routes::store::PostgresInvitations;
use crate::management_admins::adapters::{LookupUserReads, PostgresTeamReads};
use crate::pre_call::rewrites::CliOverrides;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::{request_scheduler, routing_timeouts};
use crate::state::ServerState;
use crate::state::end_user_identity::{user_lookup, wall_clock};

pub(super) fn database(state: &ServerState) -> Option<InvitationDatabase> {
    let store = state.shared.db.as_ref()?;
    let scope = admin_scope(state)?;
    Some(InvitationDatabase {
        invitations: Arc::new(PostgresInvitations {
            store: store.as_ref().clone(),
        }),
        scope: Arc::new(scope),
    })
}

// _user_has_admin_privileges' user and team reads over the proxy's database, absent without one
pub(crate) fn admin_scope(state: &ServerState) -> Option<AdminScope> {
    let shared = &state.shared;
    let store = shared.db.as_ref()?;
    let settings = &state.end_user_identity.validation.settings;
    let lookup = user_lookup(
        Some(&RoutedStores::writer_only(Arc::clone(store))),
        &shared.auth_cache,
        settings,
        &shared.cache_writes.tasks,
    )?;
    Some(AdminScope {
        users: Arc::new(LookupUserReads {
            lookup,
            clock: wall_clock(),
            management_ttl: settings.cache.management_object_ttl,
        }),
        teams: Arc::new(PostgresTeamReads {
            store: store.as_ref().clone(),
        }),
    })
}

pub(super) fn queue(state: &Arc<ServerState>) -> QueueRouteState {
    let sections = &state.config.sections;
    let models = CompletionCatalog::new(&state.executor.model_cost.load().catalog);
    let router = request_scheduler::build(&state.config).map(|scheduler| QueueRouter {
        scheduler,
        completion: Arc::new(ScheduledChat {
            state: Arc::clone(state),
            registry: JSONProviderRegistry::load(),
            catalog: CatalogCapabilities {
                chat_models: models.chat_models,
                text_models: models.text_models,
            },
            calls: ChatCalls::new(&state.config, Arc::clone(&state.executor), state).map(Arc::new),
        }),
    });
    let timeouts = match routing_timeouts::resolve(&sections.routing_timeouts) {
        Ok(settings) => settings.router,
        Err(error) => {
            tracing::error!(%error, "using default queue timeouts");
            QueueRouteState::default().timeouts
        }
    };
    QueueRouteState {
        router,
        keepalive: sections
            .assistant_keepalive
            // ast-grep-ignore: no-long-names - the shared config field retains its wire name
            .sse_keepalive_ping_interval_seconds
            .clone(),
        failure: Some(Arc::new(FailureHook {
            logging: Arc::clone(&state.shared.proxy_logging),
            router: Arc::clone(&state.shared.router),
        })),
        completion_model: sections.moderation_model.completion_model.clone(),
        // The gateway currently rejects --model at startup and supplies no CLI overrides.
        cli_model: None,
        overrides: CliOverrides::default(),
        timeouts,
    }
}
