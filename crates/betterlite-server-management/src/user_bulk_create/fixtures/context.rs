use std::sync::Arc;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::user_fields::Settings;
use betterlite_logging::end_user::EndUserCostTrackingSettings;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::team_access::access::TeamAccess;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::key_policy_fields::KeyClock;
use crate::user_bulk_create::audit::AuditContext;
use crate::user_bulk_create::{Service, Writes};

use super::types::{FixtureError, Step};
use super::world::{NoOrgRoles, RecordingGauge, World};

pub(super) struct Context {
    now: DateTime<Utc>,
    reset: BudgetResetSettings,
    database: TimeZoneDatabase,
    settings: Settings,
    defaults: Option<DefaultUserParams>,
    access: TeamAccess,
    labels: PrometheusLabelSettings,
    caller: CallerIdentity,
    metric: GaugeField<RecordingGauge>,
}

impl Context {
    pub(super) fn new(world: &World) -> Result<Self, FixtureError> {
        Ok(Self {
            now: DateTime::from_timestamp(1_777_809_600_i64, 0)
                .ok_or(FixtureError::Injected { step: Step::Count })?,
            reset: BudgetResetSettings::default(),
            database: TimeZoneDatabase::none(),
            settings: Settings::default(),
            defaults: world
                .input
                .defaults
                .as_ref()
                .map(|values| DefaultUserParams {
                    values: values.clone(),
                }),
            access: TeamAccess {
                org_roles: Arc::new(NoOrgRoles),
            },
            labels: PrometheusLabelSettings::default(),
            caller: CallerIdentity {
                user_id: Some("caller".to_owned()),
                api_key: None,
                metadata: None,
                team_metadata: None,
            },
            metric: GaugeField {
                metric_name: "litellm_team_members_metric",
                supported_labels: vec!["team".to_owned(), "team_alias".to_owned()],
                collector: RecordingGauge {
                    state: Arc::clone(&world.state),
                },
            },
        })
    }

    pub(super) fn service<'context>(
        &'context self,
        world: &'context World,
        caller: &'context UserAPIKeyAuth,
    ) -> Service<'context, World, RecordingGauge> {
        Service {
            backend: world,
            caller,
            access: &self.access,
            settings: &self.settings,
            defaults: self.defaults.as_ref(),
            clock: KeyClock {
                now: self.now,
                reset: &self.reset,
                database: &self.database,
            },
            writes: Writes {
                users: world,
                rosters: world,
                budgets: world,
                metadata: world,
                gauge: Some(&self.metric),
                labels: LabelSource::Values {
                    settings: &self.labels,
                    end_user_settings: EndUserCostTrackingSettings::default(),
                },
                invalidation: world,
            },
            audit: AuditContext {
                sink: world,
                caller: &self.caller,
                admin_name: "proxy-admin",
            },
        }
    }
}
