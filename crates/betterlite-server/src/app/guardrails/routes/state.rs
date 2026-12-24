use std::sync::Arc;

use betterlite_auth::auth_user_lookup::error::UserLookupError;
use betterlite_auth::auth_user_lookup::lookup::{UserLookup, UserLookupRequest};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_redis::config_sync::publish::redis_config_change_publisher;
use betterlite_server_guardrails::guardrail_ports::read_through::guardrail_read_through;
use betterlite_server_guardrails::guardrails::admin_mutations::{MutationDatabase, MutationState};
use betterlite_server_guardrails::guardrails::admin_reads::state::{TeamIdsFuture, UserTeams};

use super::GuardrailRouteState;
use super::database::{Database, PolicyPersistence};
use crate::shared_ports::agents::ProxyDbObjects;
use crate::state::ServerState;
use crate::state::end_user_identity::user_lookup;

impl GuardrailRouteState {
    #[must_use]
    pub fn new(state: &ServerState) -> Self {
        let shared = &state.shared;
        let runtime = &shared.guardrails.runtime;
        let db_objects = ProxyDbObjects {
            config: Arc::clone(&shared.proxy_config),
            has_client: shared.db.is_some(),
        };
        let database = shared.db.as_ref().map(|store| {
            Arc::new(Database {
                store: Arc::clone(store),
                availability: Availability::default(),
                publish: redis_config_change_publisher(shared.redis.usage.clone()),
            })
        });
        let policies = database.as_ref().map(|client| {
            Arc::new(PolicyPersistence {
                client: Arc::clone(client),
                registry: Arc::clone(&shared.policy_registry),
                attachments: Arc::clone(&shared.attachment_registry),
            })
        });
        let users = user_lookup(
            shared.db.clone().map(RoutedStores::writer_only).as_ref(),
            &shared.auth_cache,
            &state.end_user_identity.validation.settings,
            &state.auth_key_lookup.tasks,
        );
        Self {
            runtime: Arc::clone(runtime),
            mutation: MutationState {
                database: database.map(|review_rows| MutationDatabase {
                    runtime: Arc::clone(runtime),
                    review_rows,
                }),
            },
            read_through: Arc::new(guardrail_read_through(Arc::clone(runtime), db_objects)),
            policies,
            teams: Arc::new(Teams(users)),
        }
    }
}

struct Teams(Option<Arc<UserLookup>>);

impl UserTeams for Teams {
    fn team_ids(&self, user_id: &str) -> TeamIdsFuture<'_> {
        let id = user_id.to_owned();
        Box::pin(async move {
            let lookup = self.0.as_ref().ok_or(UserLookupError::NoDatabase)?;
            let user = lookup
                .get_user_object(UserLookupRequest {
                    user_id: Some(&id),
                    sso_user_id: None,
                    user_email: None,
                    user_id_upsert: false,
                    check_db_only: None,
                })
                .await?;
            Ok(user.map_or_else(Vec::new, |row| row.teams))
        })
    }
}
