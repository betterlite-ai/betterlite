use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::management_routes::key_routes::KeyManagementRoute;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::roster::member_has_permission;
use betterlite_server_management::member_router_writes::dependencies::{
    MemberCatalog, MemberRouterServices,
};
use betterlite_server_management::member_router_writes::error::MemberRouterError;
use betterlite_server_management::member_router_writes::{
    MemberAutoRouterWrite, MemberRouterWriteRequest, authorize_member_router_write,
};
use betterlite_server_management::model_capability_slot::member::{MemberPolicy, MemberWrite};
use betterlite_server_management::model_capability_slot::{SlotError, SlotGrant, SlotTransaction};
use betterlite_server_management::model_team_assignment::store::RedisConfigChangePublisher;
use futures_util::future::join;

use super::member_groups::{MemberRows, scoped_lookup, serve_misses};
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::shared::routed_stores;

// B378 checks the actual key and submitted fields, before model decoding adds generated ids and defaults.
#[derive(Clone, Copy)]
pub(crate) struct Submission<'request> {
    pub actor: &'request UserAPIKeyAuth,
    pub body: &'request [u8],
}

pub(crate) struct Members<'db> {
    server: &'db Arc<ServerState>,
    pub(super) store: &'db PostgresStore,
    caller: &'db TeamCaller,
    submission: Option<Submission<'db>>,
    pub(super) reads: ReadContext,
    cipher: &'db DbCipher,
    pub(super) publisher: RedisConfigChangePublisher<'db>,
    // The generic management hooks would otherwise flatten both denials and failed reads.
    failure: Mutex<Option<Failure>>,
}

pub(crate) struct Failure {
    pub stage: Stage,
    pub cause: Arc<MemberRouterError>,
}

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Initial,
    Locked,
}

pub(crate) struct Original {
    pub model_id: String,
    pub dump: JsonObject,
}

pub(super) struct Fields {
    submitted: JsonObject,
    existing: Option<Original>,
}

pub(super) struct Decision {
    grant: MemberAutoRouterWrite,
    fields: Fields,
}

pub(crate) struct Approved<'request> {
    pub(super) inputs: &'request Members<'request>,
    pub(super) decision: Arc<Decision>,
    pub(super) rows: Option<&'request dyn MemberRows>,
}

impl<'db> Members<'db> {
    pub(crate) fn bind(
        server: &'db Arc<ServerState>,
        stores: &'db RoutedStores,
        cipher: &'db DbCipher,
        caller: &'db TeamCaller,
        input: Option<Submission<'db>>,
    ) -> Self {
        let submission = input.filter(|source| {
            TeamCaller::try_from(source.actor).is_ok_and(|actor| actor == *caller)
        });
        let settings = &server.end_user_identity.validation.settings;
        let mut reads = settings.reads(&server.auth_key_lookup.tasks);
        reads.default_deadline_seconds = reads.default_deadline_seconds.min(30.0_f64);
        Self {
            reads,
            caller,
            submission,
            server,
            store: stores.writer.as_ref(),
            cipher,
            publisher: RedisConfigChangePublisher {
                cache: server.shared.redis.usage.as_deref(),
            },
            failure: Mutex::new(None),
        }
    }

    pub(crate) fn failure(&self) -> Option<Failure> {
        self.failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    }

    fn remember(&self, stage: Stage, error: MemberRouterError) -> Arc<MemberRouterError> {
        let cause = Arc::new(error);
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(Failure {
            stage,
            cause: Arc::clone(&cause),
        });
        cause
    }

    pub(super) fn slot_error(&self, error: MemberRouterError) -> SlotError {
        let cause = self.remember(Stage::Locked, error);
        SlotError::Refused {
            status: cause
                .rejection()
                .map_or(500, |refusal| refusal.status.as_u16()),
            message: cause.to_string(),
        }
    }

    pub(crate) async fn approve(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        existing: Option<Original>,
    ) -> Result<Approved<'_>, Arc<MemberRouterError>> {
        let decision = self
            .authorize(caller, team, existing)
            .await
            .map_err(|error| self.remember(Stage::Initial, error))?;
        Ok(Approved {
            inputs: self,
            decision: Arc::new(decision),
            rows: None,
        })
    }

    async fn authorize(
        &self,
        caller: &TeamCaller,
        team: &LiteLLMTeamTable,
        existing: Option<Original>,
    ) -> Result<Decision, MemberRouterError> {
        let submission = self
            .submission
            .filter(|_| self.caller == caller)
            .ok_or(MemberRouterError::TeamDenied)?;
        let fields = Fields {
            submitted: serde_json::from_slice(submission.body).map_err(MemberRouterError::Row)?,
            existing,
        };
        let grant = self.initial_check(submission.actor, team, &fields).await?;
        Ok(Decision { grant, fields })
    }

    pub(super) fn runtime(
        &self,
    ) -> Result<(Arc<CentralPorts>, Arc<ProxyRouter>), MemberRouterError> {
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

    pub(super) async fn verify(
        &self,
        actor: &UserAPIKeyAuth,
        team: &LiteLLMTeamTable,
        fields: &Fields,
        rows: &dyn MemberRows,
    ) -> Result<MemberAutoRouterWrite, MemberRouterError> {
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
        let indexes = router.indexes_snapshot();
        let (lookup, misses) = scoped_lookup(&ports.team_lookup);
        let check = async move {
            let services = MemberRouterServices {
                objects: Some(rows),
                admission: &admission,
                lookup: Some(&lookup),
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
            Box::pin(decision).await
        };
        let (result, ()) = join(check, serve_misses(rows, misses)).await;
        result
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

impl SlotGrant for Approved<'_> {
    fn slot(&self) -> Option<MemberWrite<'_>> {
        let grant = &self.decision.grant;
        let existing = self.decision.fields.existing.as_ref();
        Some(MemberWrite {
            backend: self,
            policy: self,
            catalog: None,
            team_id: &grant.team_id,
            actor_id: self.inputs.caller.user_id.as_deref(),
            model_id: existing.map(|row| row.model_id.as_str()),
            updated_at: grant.updated_at.as_ref(),
            public_name: &grant.public_name,
        })
    }
}

#[async_trait]
impl MemberPolicy for Approved<'_> {
    async fn authorize_team(&self, team: &LiteLLMTeamTable) -> Result<(), SlotError> {
        // The key and role were validated by B378. Recheck all mutable team gates before conflicts.
        let current = &team.fields.base;
        let manage = KeyManagementRoute::AutoRouterManage.value();
        if current.team_id != self.decision.grant.team_id
            || current.blocked
            || !member_has_permission(self.inputs.caller, current, manage)
        {
            return Err(self.inputs.slot_error(MemberRouterError::TeamDenied));
        }
        Ok(())
    }

    async fn authorize_dependencies(
        &self,
        _transaction: &dyn SlotTransaction,
        team: &LiteLLMTeamTable,
    ) -> Result<(), SlotError> {
        let rows = self.rows.ok_or(SlotError::Unavailable)?;
        self.inputs
            .verify(
                &self.decision.grant.actor,
                team,
                &self.decision.fields,
                rows,
            )
            .await
            .map_err(|error| self.inputs.slot_error(error))?;
        Ok(())
    }
}
