use std::collections::BTreeMap;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_config::sections::team_fields::Settings as TeamFieldsSettings;
use betterlite_db::budget_permission_rows::JsonData;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::team_fields::rows::GeneralSettingsMap;
use crate::team_update::execute::TeamUpdateSettings;

pub(crate) struct Harness {
    pub general: GeneralSettingsMap,
    pub team_fields: TeamFieldsSettings,
    pub budget_reset: BudgetResetSettings,
    pub zones: TimeZoneDatabase,
    pub now: DateTime<Utc>,
}

impl Harness {
    pub(crate) fn new() -> Self {
        let zones = TimeZoneDatabase::from_env();
        let now = DateTime::parse_from_rfc3339("2026-05-01T10:00:00Z")
            .expect("a fixed clock")
            .with_timezone(&Utc);
        let value = serde_json::to_value(JsonData::Object(BTreeMap::new()))
            .expect("an empty settings document");
        let general =
            GeneralSettingsMap::from_value(&value).expect("an empty general settings map");
        Self {
            general,
            team_fields: TeamFieldsSettings::default(),
            budget_reset: BudgetResetSettings::default(),
            zones,
            now,
        }
    }

    pub(crate) fn editable(mut self, fields: &[&str]) -> Self {
        let names = JsonData::Array(
            fields
                .iter()
                .map(|name| JsonData::String((*name).to_owned()))
                .collect(),
        );
        let entries = JsonData::Object(BTreeMap::from([(
            EDITABLE_FIELDS_SETTING.to_owned(),
            names,
        )]));
        let value = serde_json::to_value(entries).expect("a settings document");
        self.general = GeneralSettingsMap::from_value(&value).expect("a settings map");
        self
    }

    pub(crate) fn settings(&self) -> TeamUpdateSettings<'_> {
        TeamUpdateSettings {
            general: &self.general,
            team_fields: &self.team_fields,
            budget_reset: &self.budget_reset,
            database_tz: &self.zones,
            now: self.now,
        }
    }
}
