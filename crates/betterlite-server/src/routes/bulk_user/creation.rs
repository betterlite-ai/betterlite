use super::audit::{Audits, build};
use super::backend::delete_error;
use super::budgets::Budgets;
use super::collaborators::Creation;
use super::error::BackendError;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::bulk_team_removal::caller::RemovalCaller;
use betterlite_server_management::bulk_user_routes::{Call, Failure};
use betterlite_server_management::bulk_user_write::postgres::roster::PostgresTeamRoster;
use betterlite_server_management::bulk_user_write::postgres::user_table::PostgresUserTable;
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::user_bulk_create::audit::AuditContext;
use betterlite_server_management::user_bulk_create::{Service, Writes};
use betterlite_server_management::user_bulk_delete::error::UserBatchError;
use betterlite_server_management::user_contracts::bulk_new::{
    BulkNewUserItem, BulkNewUserResponse,
};
use betterlite_server_spend::budget_api::values::BudgetResetClock;
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;

struct CreationCall<'call> {
    context: &'call Creation<'call>,
    call: &'call Call<'call>,
    actor: CallerIdentity,
    access: TeamAccess,
    timezone: TimeZoneDatabase,
    audits: Audits,
}

impl Creation<'_> {
    pub(super) async fn create_users(
        &self,
        users: &[BulkNewUserItem],
        call: &Call<'_>,
    ) -> Result<BulkNewUserResponse, Failure<BackendError>> {
        let access = self
            .backend
            .server
            .auth_key_validation
            .user_lookup(&self.backend.server, Some(call.tasks))
            .map(TeamAccess::from)
            .ok_or(Failure::Exception(BackendError::Unavailable))?;
        let actor = RemovalCaller::from_auth(call.auth)
            .map_err(|error| delete_error(UserBatchError::from(error)))?
            .identity();
        let creation = CreationCall {
            context: self,
            call,
            actor,
            access,
            timezone: TimeZoneDatabase::from_env(),
            audits: build(self.backend, call.tasks),
        };
        creation.write(users).await
    }
}

impl CreationCall<'_> {
    async fn write(
        &self,
        users: &[BulkNewUserItem],
    ) -> Result<BulkNewUserResponse, Failure<BackendError>> {
        let labels = PrometheusLabelSettings::with_defaults();
        let budgets = Budgets {
            actor: self
                .actor
                .user_id
                .as_deref()
                .unwrap_or(LITELLM_PROXY_ADMIN_NAME),
            clock: BudgetResetClock {
                now: Utc::now(),
                settings: &self.context.backend.server.config.sections.budget_reset,
                database: &self.timezone,
            },
        };
        let table = PostgresUserTable {
            store: self.context.backend.store.as_ref().clone(),
        };
        let roster = PostgresTeamRoster {
            store: self.context.backend.store.as_ref().clone(),
        };
        self.persist(
            users,
            Writes {
                users: &table,
                rosters: &roster,
                budgets: &budgets,
                metadata: self.context,
                invalidation: self.context,
                gauge: None,
                labels: LabelSource::Values {
                    settings: &labels,
                    end_user_settings: EndUserCostTrackingSettings::default(),
                },
            },
        )
        .await
    }

    async fn persist(
        &self,
        users: &[BulkNewUserItem],
        writes: Writes<'_, NoOpMetric>,
    ) -> Result<BulkNewUserResponse, Failure<BackendError>> {
        let sections = &self.context.backend.server.config.sections;
        let service = Service {
            backend: self.context,
            caller: self.call.auth,
            access: &self.access,
            settings: &sections.user_fields,
            defaults: sections
                .auth_user_lookup
                .default_internal_user_params
                .as_ref(),
            clock: KeyClock {
                now: Utc::now(),
                reset: &sections.budget_reset,
                database: &self.timezone,
            },
            writes,
            audit: AuditContext {
                sink: &self.audits.users,
                caller: &self.actor,
                admin_name: LITELLM_PROXY_ADMIN_NAME,
            },
        };
        service
            .create(users)
            .await
            .map_err(|error| Failure::Exception(BackendError::from(error)))
    }
}
