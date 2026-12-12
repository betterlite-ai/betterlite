use crate::key_create_caller::CreateCaller;
use crate::oauth_callback::Dashboard;
use crate::password_login::experimental::ExperimentalIssuer;
use crate::sso_browser_session::custom::CustomSso;
use crate::sso_browser_session::{BrowserSession, DashboardKeys};
use crate::sso_identity_bridge::enrollment::InteractiveEnroller;
use crate::sso_user_sync::service::{SsoSync, SsoUserLookup};
use crate::sso_user_sync::writes::SsoUserWrites;
use crate::user_fields::duplicates::DuplicateUserLookup;
use crate::user_fields::membership::{OrganizationMemberAdder, TeamMemberAdder};
use crate::user_fields::projections::UserTeamRow;
use crate::user_management::{CreateEffects, CreateRun, CreateSettings};
use betterlite_auth::auth_user_lookup::cache::UserCache;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_config::sso_browser_session::Policy;
use betterlite_config::sso_identity_bridge::SsoIdentityBridgeSettings;
use betterlite_config::sso_user_sync::Settings;
use betterlite_config::types::Config;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::sso_assertion_rows::PostgresAssertionRows;
use betterlite_mcp::sso_assertions::store::DbSsoAssertionStore;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use std::sync::Arc;

pub struct Database<Effects, Enroller> {
    pub rows: Arc<dyn SsoSettingsRows>,
    pub effects: Arc<Effects>,
    pub lookup: Arc<dyn SsoUserLookup>,
    pub writes: Arc<dyn SsoUserWrites>,
    pub cache: Arc<dyn UserCache>,
    pub duplicates: Arc<dyn DuplicateUserLookup>,
    pub team_rows: Arc<dyn UserTeamRow>,
    pub team_adder: Arc<dyn TeamMemberAdder>,
    pub org_adder: Arc<dyn OrganizationMemberAdder>,
    pub enroller: Arc<Enroller>,
    pub keys: Arc<dyn DashboardKeys>,
    pub experimental: Arc<dyn ExperimentalIssuer>,
    pub zones: TimeZoneDatabase,
    pub caller: CreateCaller,
    pub auth: UserAPIKeyAuth,
}

pub(super) struct Session<Effects, Enroller> {
    pub(super) assertions: Arc<DbSsoAssertionStore<PostgresAssertionRows>>,
    pub(super) db: Arc<Database<Effects, Enroller>>,
    pub(super) policy: Policy,
    pub(super) sync: Settings,
    pub(super) hook: Option<Arc<CustomSso>>,
    pub(super) clock: Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>,
}

type Prepared<'login, Effects, Enroller> =
    (BrowserSession<'login, Enroller>, CreateRun<'login, Effects>);

impl<Effects, Enroller> Dashboard for Session<Effects, Enroller>
where
    Effects: CreateEffects,
    Enroller: InteractiveEnroller + Send + Sync,
{
    type Effects = Effects;
    type Enroller = Enroller;

    fn prepare<'login>(
        &'login self,
        config: &'login Config,
        bridge: &'login SsoIdentityBridgeSettings,
    ) -> Prepared<'login, Effects, Enroller> {
        let db = &self.db;
        let browser = BrowserSession {
            config,
            bridge,
            policy: &self.policy,
            hook: self.hook.as_deref(),
            sync: SsoSync {
                settings: &self.sync,
                jwt: Some(&config.sections.jwt_settings),
                lookup: db.lookup.as_ref(),
                writes: db.writes.as_ref(),
                cache: db.cache.as_ref(),
                team_adder: db.team_adder.as_ref(),
            },
            keys: Some(db.keys.as_ref()),
            experimental: db.experimental.as_ref(),
            enroller: db.enroller.as_ref(),
            assertions: &self.assertions,
        };
        (browser, db.creation(config, (self.clock)()))
    }
}

impl<Effects, Enroller> Database<Effects, Enroller> {
    fn creation<'login>(
        &'login self,
        config: &'login Config,
        now: DateTime<Utc>,
    ) -> CreateRun<'login, Effects> {
        let sections = &config.sections;
        CreateRun {
            effects: &self.effects,
            duplicates: Some(self.duplicates.as_ref()),
            team_rows: self.team_rows.as_ref(),
            team_adder: self.team_adder.as_ref(),
            org_adder: self.org_adder.as_ref(),
            auth: &self.auth,
            caller: &self.caller,
            settings: CreateSettings {
                fields: &sections.user_fields,
                defaults: sections
                    .auth_user_lookup
                    .default_internal_user_params
                    .as_ref(),
                teams: &sections.default_user_teams,
                reset: &sections.budget_reset,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
                zones: &self.zones,
            },
        }
    }
}
