use std::collections::BTreeMap;

use betterlite_postgres_fixture::seed::{FixtureSeed, UserRow};

// The UI_USERNAME login updates this proxy admin row, so it has to exist before the first sign-in.
pub(crate) fn admin_seed() -> FixtureSeed {
    FixtureSeed {
        users: vec![UserRow {
            user_id: "default_user_id".to_owned(),
            user_email: Some("admin@example.com".to_owned()),
            models: Vec::new(),
        }],
        keys: Vec::new(),
        teams: Vec::new(),
        memberships: Vec::new(),
        organization_memberships: Vec::new(),
        budgets: Vec::new(),
        projects: Vec::new(),
        access_groups: Vec::new(),
        jwt_mappings: Vec::new(),
        daily_usage: None,
        finops: None,
        scim: None,
        discovery_skills: None,
        search_tools: None,
        credentials: None,
        dashboard: None,
        dashboard_governance: None,
        config_overrides: BTreeMap::new(),
        ui_settings: BTreeMap::new(),
    }
}
