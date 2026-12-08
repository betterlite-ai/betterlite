use std::collections::BTreeMap;

use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_core::budget_reset::compute_budget_reset_at;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::search_tools::convert::isoformat;
use betterlite_db::team_rows::member::Member;
use betterlite_models::decisions::Json;
use betterlite_server_base::management_guards::metadata::{
    METADATA_FIELDS, PREMIUM_METADATA_FIELDS, set_object_metadata_field,
};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::key_policy_fields::{microsecond_precision, zulu_datetime};
use crate::team_callbacks::cipher::CallbackVarsCipher;
use crate::team_request_contracts::create::NewTeamRequest;
use crate::team_request_contracts::shared::RequestProjection as _;

use super::error::TeamCreateError;

// the NewTeamRequest members LiteLLM_TeamTable declares as columns, in the model's declaration order
const TEAM_COLUMNS: [&str; 25] = [
    "team_alias",
    "team_id",
    "organization_id",
    "admins",
    "members",
    "team_member_permissions",
    "metadata",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "max_budget",
    "soft_budget",
    "budget_duration",
    "budget_limits",
    "models",
    "blocked",
    "router_settings",
    "access_group_ids",
    "default_team_member_models",
    "policies",
    "model_max_budget",
    "model_spend",
    "allow_team_guardrail_config",
    "object_permission",
    "members_with_roles",
];

// A LiteLLM_TeamTable(...)**data_json construct: the declared fields, their defaults and the model_id.
pub fn project(
    request: &NewTeamRequest,
    team_id: &str,
    model_id: Option<i64>,
) -> Result<BTreeMap<String, JsonData>, TeamCreateError> {
    let resolved = request
        .resolved()
        .map_err(|error| TeamCreateError::failure(error.to_string()))?;
    let JsonData::Object(declared) = resolved else {
        return Err(TeamCreateError::failure(
            "the new team request does not serialize to an object",
        ));
    };
    let mut fields = BTreeMap::new();
    for name in TEAM_COLUMNS {
        if let Some(value) = declared.get(name) {
            if !matches!(value, JsonData::Null) {
                fields.insert(name.to_owned(), value.clone());
            }
        }
    }
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    // the TeamBase and LiteLLM_TeamTable defaults model_dump keeps, since they are never None
    if !fields.contains_key("admins") {
        fields.insert("admins".to_owned(), JsonData::Array(Vec::new()));
    }
    if !fields.contains_key("members") {
        fields.insert("members".to_owned(), JsonData::Array(Vec::new()));
    }
    if !fields.contains_key("models") {
        fields.insert("models".to_owned(), JsonData::Array(Vec::new()));
    }
    if !fields.contains_key("blocked") {
        fields.insert("blocked".to_owned(), JsonData::Bool(false));
    }
    if !fields.contains_key("model_spend") {
        fields.insert(
            "model_spend".to_owned(),
            JsonData::Object(BTreeMap::new()),
        );
    }
    if !matches!(fields.get("model_max_budget"), Some(JsonData::Object(_))) {
        fields.insert(
            "model_max_budget".to_owned(),
            JsonData::Object(BTreeMap::new()),
        );
    }
    fields.insert(
        "allow_team_guardrail_config".to_owned(),
        JsonData::Bool(false),
    );
    fields.insert(
        "members_with_roles".to_owned(),
        JsonData::Array(Vec::new()),
    );
    if let Some(model_id) = model_id {
        fields.insert("model_id".to_owned(), JsonData::Number(model_id.into()));
    }
    Ok(fields)
}

// The premium then ordinary metadata movers, every value taken from the request as the source's getattr reads it.
pub fn move_metadata_fields(
    fields: &mut BTreeMap<String, JsonData>,
    request: &NewTeamRequest,
) -> Result<(), TeamCreateError> {
    let resolved = request
        .resolved()
        .map_err(|error| TeamCreateError::failure(error.to_string()))?;
    let JsonData::Object(values) = resolved else {
        return Err(TeamCreateError::failure(
            "the new team request does not serialize to an object",
        ));
    };
    let mut metadata: Option<BTreeMap<String, JsonData>> = match fields.get("metadata") {
        Some(JsonData::Object(entries)) => Some(entries.clone()),
        Some(JsonData::Null) | None => None,
        Some(
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_),
        ) => {
            return Err(TeamCreateError::failure(
                "the team metadata is not a JSON object",
            ));
        }
    };
    for name in PREMIUM_METADATA_FIELDS.into_iter().chain(METADATA_FIELDS) {
        let Some(value) = values.get(name) else {
            continue;
        };
        if matches!(value, JsonData::Null) {
            continue;
        }
        set_object_metadata_field(&mut metadata, name, value.clone());
    }
    if let Some(metadata) = metadata {
        fields.insert("metadata".to_owned(), JsonData::Object(metadata));
    }
    Ok(())
}

pub struct FieldReset<'a> {
    pub settings: &'a BudgetResetSettings,
    pub now: DateTime<Utc>,
    pub database: &'a TimeZoneDatabase,
}

// The row image the audit event carries, before the metadata is encrypted and the roster is emptied.
pub struct Snapshot {
    pub fields: BTreeMap<String, JsonData>,
}

impl Snapshot {
    #[must_use]
    pub fn with_roster(&self, roster: &[Member]) -> Self {
        let members = roster
            .iter()
            .filter_map(|member| serde_json::to_value(member).ok())
            .filter_map(|value| serde_json::from_value(value).ok())
            .collect();
        let mut fields = self.fields.clone();
        fields.insert("members_with_roles".to_owned(), JsonData::Array(members));
        Self { fields }
    }

    pub fn encode(&self) -> Result<String, TeamCreateError> {
        let text = serde_json::to_string(&self.fields)
            .map_err(|error| TeamCreateError::failure(error.to_string()))?;
        serde_json::to_string(&JsonData::String(text))
            .map_err(|error| TeamCreateError::failure(error.to_string()))
    }
}

// budget_reset_at, the budget windows' reset_at, the empty roster and the router_settings object, then metadata encryption.
pub fn finish(
    fields: &mut BTreeMap<String, JsonData>,
    request: &NewTeamRequest,
    reset: &FieldReset<'_>,
    cipher: &dyn CallbackVarsCipher,
) -> Result<Snapshot, TeamCreateError> {
    move_metadata_fields(fields, request)?;
    let mut image = Snapshot {
        fields: fields.clone(),
    };
    if let Some(JsonData::String(duration)) = fields.get("budget_duration").cloned() {
        let reset_at = reset_time(&duration, reset)?;
        fields.insert(
            "budget_reset_at".to_owned(),
            JsonData::String(timestamp_text(reset_at)),
        );
        image.fields.insert(
            "budget_reset_at".to_owned(),
            JsonData::String(zulu_datetime(microsecond_precision(reset_at))),
        );
    }
    initialize_windows(fields, reset)?;
    initialize_windows(&mut image.fields, reset)?;
    fields.insert(
        "members_with_roles".to_owned(),
        JsonData::Array(Vec::new()),
    );
    image
        .fields
        .insert("members_with_roles".to_owned(), JsonData::Array(Vec::new()));
    let router_settings = request.team.router_settings.clone().unwrap_or_default();
    fields.insert(
        "router_settings".to_owned(),
        JsonData::Object(router_settings.clone()),
    );
    if request.team.router_settings.is_some() {
        image
            .fields
            .insert("router_settings".to_owned(), JsonData::Object(router_settings));
    } else {
        image.fields.remove("router_settings");
    }
    encrypt_metadata(fields, cipher)?;
    Ok(image)
}

fn reset_time(
    duration: &str,
    reset: &FieldReset<'_>,
) -> Result<DateTime<Utc>, TeamCreateError> {
    compute_budget_reset_at(duration, reset.settings, reset.now, reset.database)
        .map(|computed| computed.instant)
        .map_err(|error| TeamCreateError::failure(error.to_string()))
}

// budget_limits windows get an isoformat reset_at written into the stored JSON
fn initialize_windows(
    fields: &mut BTreeMap<String, JsonData>,
    reset: &FieldReset<'_>,
) -> Result<(), TeamCreateError> {
    let Some(JsonData::Array(windows)) = fields.get_mut("budget_limits") else {
        return Ok(());
    };
    for window in windows {
        let JsonData::Object(entries) = window else {
            return Err(TeamCreateError::failure(
                "a budget_limits window is not an object",
            ));
        };
        let Some(JsonData::String(duration)) = entries.get("budget_duration").cloned() else {
            return Err(TeamCreateError::failure(
                "a budget_limits window has no budget_duration",
            ));
        };
        let reset_at = reset_time(&duration, reset)?;
        entries.insert(
            "reset_at".to_owned(),
            JsonData::String(isoformat(reset_at)),
        );
    }
    Ok(())
}

fn encrypt_metadata(
    fields: &mut BTreeMap<String, JsonData>,
    cipher: &dyn CallbackVarsCipher,
) -> Result<(), TeamCreateError> {
    let Some(metadata) = fields.get("metadata").cloned() else {
        return Ok(());
    };
    let plain: Json = serde_json::to_value(&metadata)
        .and_then(serde_json::from_value)
        .map_err(|error| TeamCreateError::failure(error.to_string()))?;
    // encrypt_callback_vars answers the value it was given when the cipher cannot encrypt it
    let Ok(encrypted) = cipher.encrypt(&plain) else {
        return Ok(());
    };
    let encrypted: JsonData = serde_json::to_value(&encrypted)
        .and_then(serde_json::from_value)
        .map_err(|error| TeamCreateError::failure(error.to_string()))?;
    fields.insert("metadata".to_owned(), encrypted);
    Ok(())
}

// the stored TIMESTAMP(3) column text
fn timestamp_text(instant: DateTime<Utc>) -> String {
    instant.naive_utc().format("%Y-%m-%dT%H:%M:%S%.f").to_string()
}
