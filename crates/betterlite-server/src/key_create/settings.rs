use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::key_access::Settings as KeyAccessSettings;
use betterlite_config::sections::key_create::DefaultKeyGenerateParams;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_config::sections::key_policy_fields::AliasRule;
use betterlite_logging::callback_config::FeatureFlags;
use jiff::tz::TimeZoneDatabase;

// The pinned settings _common_key_generation_helper reads, resolved once at startup and passed typed.
pub struct CreateSettings<'settings> {
    pub defaults: Option<&'settings DefaultKeyGenerateParams>,
    pub upperbounds: Option<&'settings UpperboundKeyGenerateParams>,
    pub budget_reset: &'settings BudgetResetSettings,
    pub database_tz: &'settings TimeZoneDatabase,
    pub flags: FeatureFlags,
    pub key_access: &'settings KeyAccessSettings,
    pub minimum_custom_key_length: i64,
    pub admin_name: Option<&'settings str>,
    pub alias_rule: Option<AliasRule<'settings>>,
}

impl CreateSettings<'_> {
    // litellm_proxy_admin_name stands in for a missing caller user_id on the soft-budget row
    #[must_use]
    pub fn actor<'actor>(&'actor self, user_id: Option<&'actor str>) -> Option<&'actor str> {
        user_id.or(self.admin_name)
    }
}
