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

pub(super) struct CreationCall<'call> {
    context: &'call Creation<'call>,
    call: &'call Call<'call>,
    actor: CallerIdentity,
    access: TeamAccess,
    clock: KeyClock<'call>,
    audits: Audits,
    budgets: Budgets<'call>,
    table: PostgresUserTable,
    roster: PostgresTeamRoster,
    labels: PrometheusLabelSettings,
}

impl<'call> Creation<'call> {
    pub(super) fn prepare(
        &'call self,
        call: &'call Call<'call>,
        clock: KeyClock<'call>,
    ) -> Result<CreationCall<'call>, Failure<BackendError>> {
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
        let budgets = Budgets {
            actor: actor
                .user_id
                .clone()
                .unwrap_or_else(|| LITELLM_PROXY_ADMIN_NAME.to_owned()),
            clock: BudgetResetClock {
                now: clock.now,
                settings: clock.reset,
                database: clock.database,
            },
        };
        Ok(CreationCall {
            context: self,
            call,
            actor,
            access,
            clock,
            audits: build(&self.backend.server),
            budgets,
            table: PostgresUserTable {
                store: self.backend.stores.writer.as_ref().clone(),
            },
            roster: PostgresTeamRoster {
                store: self.backend.stores.writer.as_ref().clone(),
            },
            labels: PrometheusLabelSettings::with_defaults(),
        })
    }
}

impl CreationCall<'_> {
    pub(super) async fn run(
        &self,
        users: &[BulkNewUserItem],
    ) -> Result<BulkNewUserResponse, Failure<BackendError>> {
        let server = &self.context.backend.server;
        let sections = &server.config.sections;
        // the bulk create reads litellm.default_internal_user_params per call, which a stored row sets
        let defaults = server.creation_defaults.users();
        let service = Service::<_, NoOpMetric> {
            backend: self.context,
            caller: self.call.auth,
            access: &self.access,
            settings: &sections.user_fields,
            defaults: defaults.params.as_ref(),
            clock: self.clock,
            writes: Writes {
                users: &self.table,
                rosters: &self.roster,
                budgets: &self.budgets,
                metadata: self.context,
                invalidation: self.context,
                gauge: None,
                labels: LabelSource::Values {
                    settings: &self.labels,
                    end_user_settings: EndUserCostTrackingSettings::default(),
                },
            },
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
