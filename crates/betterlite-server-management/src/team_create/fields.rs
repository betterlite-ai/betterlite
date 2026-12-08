mod columns;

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

use self::columns::{copy_columns, insert_defaults, insert_model_id};
use super::error::TeamCreateError;

// A LiteLLM_TeamTable(...)**data_json construct: the declared fields, their defaults and the model_id.
pub fn project(
    request: &NewTeamRequest,
    team_id: &str,
    model_id: Option<i64>,
) -> Result<BTreeMap<String, JsonData>, TeamCreateError> {
    let resolved = request
        .resolved()
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
    let JsonData::Object(declared) = resolved else {
        return Err(TeamCreateError::Failure(
            "the new team request does not serialize to an object",
        ));
    };
    let mut fields = BTreeMap::new();
    copy_columns(&mut fields, &declared);
    fields.insert("team_id".to_owned(), JsonData::String(team_id.to_owned()));
    insert_defaults(&mut fields);
    insert_model_id(&mut fields, model_id);
    Ok(fields)
}

// The premium then ordinary metadata movers, every value taken from the request as the source's getattr reads it.
pub fn move_metadata_fields(
    fields: &mut BTreeMap<String, JsonData>,
    request: &NewTeamRequest,
) -> Result<(), TeamCreateError> {
    let resolved = request
        .resolved()
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
    let JsonData::Object(values) = resolved else {
        return Err(TeamCreateError::Failure(
            "the new team request does not serialize to an object",
        ));
    };
    let mut metadata: Option<BTreeMap<String, JsonData>> = match fields.get("metadata") {
        Some(JsonData::Object(entries)) => Some(entries.clone()),
        Some(JsonData::Null) | None => None,
        Some(
            JsonData::Bool(_) | JsonData::Number(_) | JsonData::String(_) | JsonData::Array(_),
        ) => {
            return Err(TeamCreateError::Failure(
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
            .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
        serde_json::to_string(&JsonData::String(text))
            .map_err(|error| TeamCreateError::Failure(error.to_string()))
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
    apply_budget_reset(fields, &mut image.fields, reset)?;
    initialize_windows(fields, reset)?;
    initialize_windows(&mut image.fields, reset)?;
    empty_roster(fields, &mut image.fields);
    apply_router_settings(fields, request, &mut image.fields);
    encrypt_metadata(fields, cipher)?;
    Ok(image)
}

// the stored row formats naive UTC; the audit snapshot keeps the ISO zulu form
fn apply_budget_reset(
    fields: &mut BTreeMap<String, JsonData>,
    image: &mut BTreeMap<String, JsonData>,
    reset: &FieldReset<'_>,
) -> Result<(), TeamCreateError> {
    let Some(JsonData::String(duration)) = fields.get("budget_duration").cloned() else {
        return Ok(());
    };
    let reset_at = reset_time(&duration, reset)?;
    fields.insert(
        "budget_reset_at".to_owned(),
        JsonData::String(
            reset_at
                .naive_utc()
                .format("%Y-%m-%dT%H:%M:%S%.f")
                .to_string(),
        ),
    );
    image.insert(
        "budget_reset_at".to_owned(),
        JsonData::String(zulu_datetime(microsecond_precision(reset_at))),
    );
    Ok(())
}

fn empty_roster(fields: &mut BTreeMap<String, JsonData>, image: &mut BTreeMap<String, JsonData>) {
    fields.insert("members_with_roles".to_owned(), JsonData::Array(Vec::new()));
    image.insert("members_with_roles".to_owned(), JsonData::Array(Vec::new()));
}

// the row always carries an object; the snapshot only carries one the caller sent
fn apply_router_settings(
    fields: &mut BTreeMap<String, JsonData>,
    request: &NewTeamRequest,
    image: &mut BTreeMap<String, JsonData>,
) {
    let router_settings = request.team.router_settings.clone().unwrap_or_default();
    fields.insert(
        "router_settings".to_owned(),
        JsonData::Object(router_settings.clone()),
    );
    if request.team.router_settings.is_some() {
        image.insert(
            "router_settings".to_owned(),
            JsonData::Object(router_settings),
        );
    } else {
        image.remove("router_settings");
    }
}

fn reset_time(duration: &str, reset: &FieldReset<'_>) -> Result<DateTime<Utc>, TeamCreateError> {
    compute_budget_reset_at(duration, reset.settings, reset.now, reset.database)
        .map(|computed| computed.instant)
        .map_err(|error| TeamCreateError::Failure(error.to_string()))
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
            return Err(TeamCreateError::Failure(
                "a budget_limits window is not an object",
            ));
        };
        let Some(JsonData::String(duration)) = entries.get("budget_duration").cloned() else {
            return Err(TeamCreateError::Failure(
                "a budget_limits window has no budget_duration",
            ));
        };
        let reset_at = reset_time(&duration, reset)?;
        entries.insert("reset_at".to_owned(), JsonData::String(isoformat(reset_at)));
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
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
    // encrypt_callback_vars answers the value it was given when the cipher cannot encrypt it
    let Ok(encrypted) = cipher.encrypt(&plain) else {
        return Ok(());
    };
    let encrypted: JsonData = serde_json::to_value(&encrypted)
        .and_then(serde_json::from_value)
        .map_err(|error| TeamCreateError::Failure(error.to_string()))?;
    fields.insert("metadata".to_owned(), encrypted);
    Ok(())
}
