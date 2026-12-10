use super::super::{
    observed::Observed,
    ports::Recording,
    teams::{ObservedTeams, TeamRows},
};
use super::{Harness, MemoryAuth};
use crate::access_group_sync::key::postgres::PostgresKeyMembership;
use crate::key_limit_policy::upperbound::TimeContext;
use crate::key_patch_fields::Row;
use crate::key_patch_policy::deps::PatchDeps;
use crate::key_policy_fields::KeyClock;
use crate::key_reassignment::team_change::TeamChangeDeps;
use crate::key_update_write::effects::{SupervisedUpdateEvents, UpdateEffects};
use crate::key_update_write::teams::TeamChecks;
use crate::key_update_write::{
    UpdateContext, error::UpdateError, process, server::ServerEffects, teams::TeamServices,
};
use betterlite_auth::auth_invalidation::{AuthInvalidation, clock::SystemClock};
use betterlite_auth::auth_model_patterns::{
    decision::ModelAccessContext, pattern::UnresolvedProviderInference,
};
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::GatewayTeamCache;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_db::key_user_writes::{WritePorts, retry::SystemWriteClock};
use betterlite_db::tool_spend::TokioPause;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_mcp::server_record::MCPServer;
use betterlite_secrets::secret_codec::{
    Algorithm, CipherSettings, OsNonces, StoredCipher, diagnostics::TracingDiagnostics,
};
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::access::TeamAccess;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio_util::task::TaskTracker;

struct EffectPorts<'deps> {
    invalidation: &'deps AuthInvalidation,
    groups: PostgresKeyMembership<'deps>,
    tasks: PublishTasks,
    event_tasks: TaskTracker,
    registry: Vec<&'deps MCPServer>,
    cipher: StoredCipher<OsNonces, TracingDiagnostics>,
}

impl Harness {
    pub(super) async fn run_teams(
        &self,
        data: &UpdateKeyRequest,
        deps: &PatchDeps<'_>,
    ) -> Result<Row, UpdateError> {
        let invalidation = Arc::new(AuthInvalidation {
            auth: Arc::<MemoryAuth>::clone(&self.cache),
            usage: None,
            spend: Arc::<Recording>::clone(&self.recording),
            transport: Arc::<Recording>::clone(&self.recording),
            clock: Arc::new(SystemClock),
            access_group_ttl: 60.0_f64,
        });
        let lookup = self.team_lookup(&invalidation);
        let access = TeamAccess {
            org_roles: Arc::<Recording>::clone(&self.recording),
        };
        let aliases = BTreeMap::new();
        let model_context = ModelAccessContext {
            view: None,
            global_model_aliases: &aliases,
            compaction: None,
            provider: &UnresolvedProviderInference,
            max_recurse_depth: 100,
        };
        let team_services = TeamServices {
            lookup: &lookup,
            reads: self.recording.as_ref(),
            change: TeamChangeDeps {
                access: &access,
                teams: Some(&lookup),
                context: &model_context,
            },
        };
        let teams = ObservedTeams {
            native: &team_services,
            recording: &self.recording,
            missing: self.missing_team,
        };
        self.run_effects(data, deps, &teams, &invalidation).await
    }

    fn team_lookup(&self, invalidation: &Arc<AuthInvalidation>) -> TeamLookup {
        let rows = Arc::new(TeamRows {
            row: self.team.clone(),
            recording: Arc::clone(&self.recording),
        });
        TeamLookup {
            cache: Arc::new(GatewayTeamCache {
                cache: Arc::clone(&self.cache),
                invalidation: Arc::clone(invalidation),
            }),
            permission_cache: Arc::<MemoryAuth>::clone(&self.cache),
            database: self.db_present.then(|| TeamDatabase {
                store: Arc::<TeamRows>::clone(&rows),
                permission_reader: Arc::<TeamRows>::clone(&rows),
                permission_writer: Arc::<TeamRows>::clone(&rows),
            }),
            provisioner: None,
            cadence: Arc::new(Cadence::new(32, Arc::new(WallClock))),
            in_memory_ttl: 60,
        }
    }

    async fn run_effects(
        &self,
        data: &UpdateKeyRequest,
        deps: &PatchDeps<'_>,
        teams: &dyn TeamChecks,
        invalidation: &AuthInvalidation,
    ) -> Result<Row, UpdateError> {
        let ports = EffectPorts {
            invalidation,
            groups: PostgresKeyMembership {
                client: Some(self.database.prisma()),
            },
            tasks: PublishTasks::default(),
            event_tasks: TaskTracker::new(),
            registry: self.servers.iter().collect(),
            cipher: StoredCipher {
                settings: CipherSettings {
                    signing_key: Some(SecretString::from("b1220-test-key")),
                    algorithm: Algorithm::Aes256Gcm,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
        };
        let result = self.run_native(data, deps, teams, &ports).await;
        ports.tasks.shutdown().await;
        ports.event_tasks.close();
        ports.event_tasks.wait().await;
        result
    }

    async fn run_native(
        &self,
        data: &UpdateKeyRequest,
        deps: &PatchDeps<'_>,
        teams: &dyn TeamChecks,
        ports: &EffectPorts<'_>,
    ) -> Result<Row, UpdateError> {
        let events = SupervisedUpdateEvents {
            tasks: &ports.event_tasks,
            delivery: Arc::<Recording>::clone(&self.recording),
        };
        let native = ServerEffects {
            store: self.database.prisma().writer,
            writes: WritePorts {
                clock: &SystemWriteClock,
                jitter: self.recording.as_ref(),
                pause: &TokioPause,
                sink: self.recording.as_ref(),
            },
            cipher: &ports.cipher,
            clock: KeyClock {
                now: deps.clocks.reset_now,
                reset: deps.reset,
                database: deps.timezones,
            },
            flags: FeatureFlags {
                otel_v2_enabled: false,
            },
            models: None,
            configured: None,
            registry: &ports.registry,
            invalidation: ports.invalidation,
            tasks: &ports.tasks,
            endpoint: None::<&Arc<RedisAuthPubSub>>,
            groups: &ports.groups,
            group_cache: ports.invalidation,
            events: &events,
        };
        self.invoke(data, deps, teams, &native).await
    }

    async fn invoke(
        &self,
        data: &UpdateKeyRequest,
        deps: &PatchDeps<'_>,
        teams: &dyn TeamChecks,
        native: &dyn UpdateEffects,
    ) -> Result<Row, UpdateError> {
        let observed = Observed {
            native,
            recording: &self.recording,
            mode: self.mode,
        };
        process(
            data,
            UpdateContext {
                deps,
                teams,
                hooks: &self.hooks,
                upperbound: self.upperbound.as_ref(),
                time: TimeContext {
                    now: deps.clocks.reset_now,
                    timezone: None,
                    database: deps.timezones,
                },
                existing: self.existing.clone(),
                effects: &observed,
                changed_by: Some("operator"),
            },
        )
        .await
    }
}
