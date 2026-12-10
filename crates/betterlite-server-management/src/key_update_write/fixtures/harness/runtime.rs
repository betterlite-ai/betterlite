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
use crate::key_update_write::effects::SupervisedUpdateEvents;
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

const FLAGS: FeatureFlags = FeatureFlags {
    otel_v2_enabled: false,
};

struct EffectPorts<'deps> {
    invalidation: &'deps AuthInvalidation,
    groups: PostgresKeyMembership<'deps>,
    tasks: PublishTasks,
    event_tasks: TaskTracker,
    registry: Vec<&'deps MCPServer>,
    cipher: StoredCipher<OsNonces, TracingDiagnostics>,
    writes: WritePorts<'deps>,
    clock: KeyClock<'deps>,
}

impl<'deps> EffectPorts<'deps> {
    fn new(update: &'deps PendingUpdate<'_>, invalidation: &'deps AuthInvalidation) -> Self {
        Self {
            invalidation,
            groups: PostgresKeyMembership {
                client: Some(update.harness.database.prisma()),
            },
            tasks: PublishTasks::default(),
            event_tasks: TaskTracker::new(),
            registry: update.harness.servers.iter().collect(),
            writes: WritePorts {
                clock: &SystemWriteClock,
                jitter: update.harness.recording.as_ref(),
                pause: &TokioPause,
                sink: update.harness.recording.as_ref(),
            },
            clock: KeyClock {
                now: update.deps.clocks.reset_now,
                reset: update.deps.reset,
                database: update.deps.timezones,
            },
            cipher: StoredCipher {
                settings: CipherSettings {
                    signing_key: Some(SecretString::from("b1220-test-key")),
                    algorithm: Algorithm::Aes256Gcm,
                },
                nonces: OsNonces,
                diagnostics: TracingDiagnostics,
            },
        }
    }
}

fn team_lookup(harness: &Harness, invalidation: &Arc<AuthInvalidation>) -> TeamLookup {
    let rows = Arc::new(TeamRows {
        row: harness.team.clone(),
        recording: Arc::clone(&harness.recording),
    });
    TeamLookup {
        cache: Arc::new(GatewayTeamCache {
            cache: Arc::clone(&harness.cache),
            invalidation: Arc::clone(invalidation),
        }),
        permission_cache: Arc::<MemoryAuth>::clone(&harness.cache),
        database: harness.db_present.then(|| TeamDatabase {
            store: Arc::<TeamRows>::clone(&rows),
            permission_reader: Arc::<TeamRows>::clone(&rows),
            permission_writer: Arc::<TeamRows>::clone(&rows),
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(32, Arc::new(WallClock))),
        in_memory_ttl: 60,
    }
}

pub(super) struct PendingUpdate<'request> {
    pub(super) harness: &'request Harness,
    pub(super) data: &'request UpdateKeyRequest,
    pub(super) deps: &'request PatchDeps<'request>,
}

impl PendingUpdate<'_> {
    pub(super) async fn run_teams(&self) -> Result<Row, UpdateError> {
        let invalidation = Arc::new(AuthInvalidation {
            auth: Arc::<MemoryAuth>::clone(&self.harness.cache),
            usage: None,
            spend: Arc::<Recording>::clone(&self.harness.recording),
            transport: Arc::<Recording>::clone(&self.harness.recording),
            clock: Arc::new(SystemClock),
            access_group_ttl: 60.0_f64,
        });
        let lookup = team_lookup(self.harness, &invalidation);
        let access = TeamAccess {
            org_roles: Arc::<Recording>::clone(&self.harness.recording),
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
            reads: self.harness.recording.as_ref(),
            change: TeamChangeDeps {
                access: &access,
                teams: Some(&lookup),
                context: &model_context,
            },
        };
        let teams = ObservedTeams {
            native: &team_services,
            recording: &self.harness.recording,
            missing: self.harness.missing_team,
        };
        Box::pin(self.run_effects(&teams, &invalidation)).await
    }

    async fn run_effects(
        &self,
        teams: &dyn TeamChecks,
        invalidation: &AuthInvalidation,
    ) -> Result<Row, UpdateError> {
        let ports = EffectPorts::new(self, invalidation);
        let events = SupervisedUpdateEvents {
            tasks: &ports.event_tasks,
            delivery: Arc::<Recording>::clone(&self.harness.recording),
        };
        let result = Box::pin(self.run_native(teams, &ports, &events)).await;
        ports.tasks.shutdown().await;
        ports.event_tasks.close();
        ports.event_tasks.wait().await;
        result
    }

    async fn run_native(
        &self,
        teams: &dyn TeamChecks,
        ports: &EffectPorts<'_>,
        events: &SupervisedUpdateEvents<'_>,
    ) -> Result<Row, UpdateError> {
        let native = ServerEffects {
            store: self.harness.database.prisma().writer,
            writes: &ports.writes,
            cipher: &ports.cipher,
            clock: ports.clock,
            flags: FLAGS,
            models: None,
            configured: None,
            registry: &ports.registry,
            invalidation: ports.invalidation,
            tasks: &ports.tasks,
            endpoint: None::<&Arc<RedisAuthPubSub>>,
            groups: &ports.groups,
            group_cache: ports.invalidation,
            events,
        };
        let observed = Observed {
            native: &native,
            recording: &self.harness.recording,
            mode: self.harness.mode,
        };
        let context = UpdateContext {
            deps: self.deps,
            teams,
            hooks: &self.harness.hooks,
            upperbound: self.harness.upperbound.as_ref(),
            time: TimeContext {
                now: self.deps.clocks.reset_now,
                timezone: None,
                database: self.deps.timezones,
            },
            existing: self.harness.existing.clone(),
            effects: &observed,
            changed_by: Some("operator"),
        };
        Box::pin(process(self.data, context)).await
    }
}
