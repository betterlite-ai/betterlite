use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_management::member_router_writes::dependencies::{
    MemberCatalog, MemberRouterServices,
};
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::member_router_writes::{
    MemberAutoRouterWrite, MemberRouterWriteRequest, authorize_member_router_write,
};
use betterlite_server_management::model_capability_slot::member::{
    Catalog, MemberPolicy, MemberWrite,
};
use betterlite_server_management::model_capability_slot::postgres::PostgresSlot;
use betterlite_server_management::model_capability_slot::{SlotError, SlotGrant, SlotTransaction};
use betterlite_server_management::model_team_assignment::store::RedisConfigChangePublisher;
use betterlite_server_management::model_write_fields::error::Rejection;

use super::member_rows::Rows;
use super::models::Submission;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::shared::routed_stores;

pub(crate) struct Members<'db> {
    server: &'db Arc<ServerState>,
    store: &'db PostgresStore,
    submission: Option<Arc<Submission>>,
    cipher: &'db DbCipher,
    publisher: RedisConfigChangePublisher<'db>,
    // The generic management hooks flatten all member errors into 400, losing B378's status and proxy detail.
    denial: Mutex<Option<Rejection>>,
}

pub(crate) struct Original {
    pub model_id: String,
    pub dump: JsonObject,
}

struct Fields {
    submitted: JsonObject,
    existing: Option<Original>,
}

pub(crate) struct Approved<'request> {
    inputs: &'request Members<'request>,
    slot: PostgresSlot<'request>,
    catalog: Catalog,
    actor_id: Option<String>,
    grant: MemberAutoRouterWrite,
    fields: Fields,
}

impl<'db> Members<'db> {
    pub(crate) fn bind(
        server: &'db Arc<ServerState>,
        stores: &'db RoutedStores,
        cipher: &'db DbCipher,
        caller: &TeamCaller,
    ) -> Self {
        let submission = Submission::current()
            .filter(|input| TeamCaller::try_from(&input.actor).is_ok_and(|actor| actor == *caller));
        Self {
            submission,
            server,
            store: stores.writer.as_ref(),
            cipher,
            publisher: RedisConfigChangePublisher {
                cache: server.shared.redis.usage.as_deref(),
            },
            denial: Mutex::new(None),
        }
    }

    pub(crate) fn rejection(&self) -> Option<Rejection> {
        self.denial
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    pub(crate) async fn approve(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        existing: Option<Original>,
    ) -> Result<Approved<'_>, MemberRouterError> {
        self.authorize(caller, team, existing)
            .await
            .inspect_err(|error| {
                *self.denial.lock().unwrap_or_else(PoisonError::into_inner) = error.rejection();
            })
    }

    async fn authorize(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        existing: Option<Original>,
    ) -> Result<Approved<'_>, MemberRouterError> {
        let submission = self
            .submission
            .as_ref()
            .ok_or(MemberRouterError::TeamDenied)?;
        let fields = Fields {
            submitted: serde_json::from_slice(&submission.body).map_err(MemberRouterError::Row)?,
            existing,
        };
        let (grant, catalog) = self
            .verify(&submission.actor, team, &fields, reserve_names)
            .await?;
        Ok(Approved {
            inputs: self,
            slot: PostgresSlot {
                store: self.store,
                publisher: &self.publisher,
            },
            catalog,
            actor_id: caller.user_id.clone(),
            grant,
            fields,
        })
    }

    fn runtime(&self) -> Result<(Arc<CentralPorts>, Arc<ProxyRouter>), MemberRouterError> {
        let server = self.server;
        let ports = server
            .virtual_key_auth
            .central_ports
            .install(
                server,
                || routed_stores(server),
                &server.auth_key_lookup.tasks,
            )
            .ok_or(MemberRouterError::NoDatabase)?;
        let router = server
            .shared
            .router
            .get()
            .ok_or(MemberRouterError::NoDatabase)?;
        Ok((ports, router))
    }

    async fn verify<Output>(
        &self,
        actor: &UserAPIKeyAuth,
        team: &LiteLLMTeamTable,
        fields: &Fields,
        finish: fn(MemberAutoRouterWrite, &MemberRouterServices<'_>) -> Output,
    ) -> Result<Output, MemberRouterError> {
        let (ports, router) = self.runtime()?;
        let checks = &ports.collaborators;
        let access = ModelAccessContext {
            view: Some(checks.view.as_ref()),
            provider: checks.provider.as_ref(),
            global_model_aliases: &checks.global_model_aliases,
            compaction: None,
            max_recurse_depth: self.server.auth_model_patterns.max_recurse_depth,
        };
        let admission = ports.member_checks.admission(&access);
        let rows = Rows {
            memberships: admission.memberships,
            store: self.store,
        };
        let indexes = router.indexes_snapshot();
        let services = MemberRouterServices {
            objects: Some(&rows),
            admission: &admission,
            lookup: Some(&ports.team_lookup),
            cipher: self.cipher,
            catalog: MemberCatalog {
                catalog: &router.catalog_snapshot(),
                model_group_alias: &indexes.aliases,
                routing_groups: &indexes.routing_groups,
                inferred_provider: router.inferred.as_ref(),
            },
        };
        let request = fields.request();
        let decision = authorize_member_router_write(actor, team, &request, &services);
        Box::pin(decision)
            .await
            .map(|grant| finish(grant, &services))
    }
}

impl Fields {
    fn request(&self) -> MemberRouterWriteRequest<'_> {
        match &self.existing {
            Some(existing) => MemberRouterWriteRequest::Update {
                patch: &self.submitted,
                existing: &existing.dump,
            },
            None => MemberRouterWriteRequest::Create(&self.submitted),
        }
    }
}

fn reserve_names(
    grant: MemberAutoRouterWrite,
    services: &MemberRouterServices<'_>,
) -> (MemberAutoRouterWrite, Catalog) {
    let snapshot = &services.catalog;
    let catalog = Catalog {
        models: snapshot
            .catalog
            .models
            .iter()
            .map(|model| (model.model_name.clone(), model.model_info.clone()))
            .collect(),
        router_aliases: snapshot.model_group_alias.keys().cloned().collect(),
        global_aliases: services
            .admission
            .models
            .global_model_aliases
            .keys()
            .cloned()
            .collect(),
    };
    (grant, catalog)
}

impl SlotGrant for Approved<'_> {
    fn slot(&self) -> Option<MemberWrite<'_>> {
        Some(MemberWrite {
            backend: &self.slot,
            policy: self,
            catalog: Some(&self.catalog),
            team_id: &self.grant.team_id,
            actor_id: self.actor_id.as_deref(),
            // Lock the row selected by the path even if a legacy model_info has no id.
            model_id: self
                .fields
                .existing
                .as_ref()
                .map(|row| row.model_id.as_str()),
            updated_at: self.grant.updated_at.as_ref(),
            public_name: &self.grant.public_name,
        })
    }
}

#[async_trait]
impl MemberPolicy for Approved<'_> {
    async fn authorize_team(&self, team: &LiteLLMTeamTable) -> Result<(), SlotError> {
        if team.fields.base.blocked || team.fields.base.team_id != self.grant.team_id {
            return Err(SlotError::Unavailable);
        }
        Ok(())
    }

    async fn authorize_dependencies(
        &self,
        _transaction: &dyn SlotTransaction,
        team: &LiteLLMTeamTable,
    ) -> Result<(), SlotError> {
        // The team and deployment are now locked. Recheck the roster and every dependency against the live grants.
        self.inputs
            .verify(
                &self.grant.actor,
                team,
                &self.fields,
                |_grant, _services| (),
            )
            .await
            .map_err(|error| {
                *self
                    .inputs
                    .denial
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = error.rejection();
                SlotError::Unavailable
            })?;
        Ok(())
    }
}
