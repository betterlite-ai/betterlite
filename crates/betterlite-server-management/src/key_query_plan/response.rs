use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDateTime, Utc};
use serde::ser::Error as _;
use serde::{Serialize, Serializer};

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::DeletedVerificationToken;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::key_query_plan::KeyQueryPlanError;
use crate::key_query_plan::plan::KeyTable;

pub type KeyRow = BTreeMap<String, JsonData>;

// the datetime columns of a verification token row; an archived row adds deleted_at
const KEY_TIMESTAMPS: [&str; 9] = [
    "budget_reset_at",
    "created_at",
    "deleted_at",
    "expires",
    "key_rotation_at",
    "last_active",
    "last_rotation_at",
    "settings_updated_at",
    "updated_at",
];
// the joined budget row reaches the answer as raw JSON, so its datetimes need the same text
const BUDGET_TIMESTAMPS: [&str; 4] = [
    "budget_reset_at",
    "created_at",
    "temp_budget_expiry",
    "updated_at",
];
const USER_TIMESTAMPS: [&str; 4] = [
    "budget_reset_at",
    "created_at",
    "last_breach_check_at",
    "updated_at",
];
// prisma names the user relations a plain find never loads, and its dump writes each one as null
const UNLOADED_USER_RELATIONS: [&str; 5] = [
    "invitations_created",
    "invitations_updated",
    "invitations_user",
    "litellm_organization_table",
    "verified_subjects",
];

#[derive(Debug, Clone)]
pub enum KeyListEntry {
    Token(String),
    Auth(Box<UserAPIKeyAuth>),
    Deleted(Box<DeletedVerificationToken>),
}

// ast-grep-ignore: no-custom-serde
impl Serialize for KeyListEntry {
    // ast-grep-ignore: no-custom-serde
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Token(token) => token.serialize(serializer),
            Self::Auth(auth) => write_entry(auth, serializer),
            Self::Deleted(deleted) => write_entry(deleted, serializer),
        }
    }
}

// ast-grep-ignore: no-custom-serde
fn write_entry<T, S>(entry: &T, serializer: S) -> Result<S::Ok, S::Error>
where
    T: Serialize,
    S: Serializer,
{
    // LiteLLM answers pydantic's datetime text where the stored row holds chrono's, so the entry is serialized once and its known datetime fields are rewritten
    let document = serde_json::to_string(entry).map_err(S::Error::custom)?;
    let mut value: JsonData = serde_json::from_str(&document).map_err(S::Error::custom)?;
    if let JsonData::Object(fields) = &mut value {
        rewrite_timestamps(fields, &KEY_TIMESTAMPS);
        if let Some(JsonData::Object(budget)) = fields.get_mut("litellm_budget_table") {
            rewrite_timestamps(budget, &BUDGET_TIMESTAMPS);
        }
        if let Some(JsonData::Object(user)) = fields.get_mut("user") {
            rewrite_timestamps(user, &USER_TIMESTAMPS);
        }
    }
    value.serialize(serializer)
}

fn rewrite_timestamps(fields: &mut BTreeMap<String, JsonData>, names: &[&str]) {
    for name in names {
        let converted = match fields.get(*name) {
            Some(JsonData::String(text)) => pydantic_timestamp(text),
            Some(
                JsonData::Null
                | JsonData::Bool(_)
                | JsonData::Number(_)
                | JsonData::Array(_)
                | JsonData::Object(_),
            )
            | None => None,
        };
        if let Some(text) = converted {
            fields.insert(String::from(*name), JsonData::String(text));
        }
    }
}

// pydantic writes a UTC datetime with a literal Z and six fractional digits only when they are non-zero
fn pydantic_timestamp(text: &str) -> Option<String> {
    let utc = DateTime::parse_from_rfc3339(text)
        .map(|value| value.with_timezone(&Utc))
        .or_else(|_error| {
            NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").map(NaiveDateTime::and_utc)
        })
        .ok()?;
    Some(if utc.timestamp_subsec_nanos() == 0 {
        utc.format("%Y-%m-%dT%H:%M:%SZ").to_string()
    } else {
        utc.format("%Y-%m-%dT%H:%M:%S.%6fZ").to_string()
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct KeyListResponseObject {
    pub keys: Vec<KeyListEntry>,
    pub total_count: Option<i64>,
    pub current_page: Option<i64>,
    pub total_pages: Option<i64>,
}

pub fn entry_for_row(
    mut row: KeyRow,
    table: KeyTable,
    full_object: bool,
) -> Result<KeyListEntry, KeyQueryPlanError> {
    if full_object {
        // the flattened token decodes through serde's buffered Content, where a null option reaches a visitor that rejects it, and LiteLLM reads null as the field's default
        row.retain(|_, value| !matches!(value, JsonData::Null));
        return Ok(match table {
            KeyTable::Live => {
                let auth = UserAPIKeyAuth::construct(AuthInput::Dict(row))?;
                KeyListEntry::Auth(Box::new(auth))
            }
            KeyTable::Deleted => KeyListEntry::Deleted(Box::new(deleted_row(&row)?)),
        });
    }
    let Some(JsonData::String(token)) = row.get("token") else {
        return Err(KeyQueryPlanError::MissingToken);
    };
    Ok(KeyListEntry::Token(token.clone()))
}

// the archived table is dumped through its own model, which keeps the deletion metadata
fn deleted_row(row: &KeyRow) -> Result<DeletedVerificationToken, KeyQueryPlanError> {
    let document =
        serde_json::to_string(&JsonData::Object(row.clone())).map_err(KeyQueryPlanError::Row)?;
    serde_json::from_str(&document).map_err(KeyQueryPlanError::Row)
}

// model_dump for the owner and the three creator fields LiteLLM copies out of the user row
pub fn attach_user_expansion(
    row: &mut KeyRow,
    users: &BTreeMap<String, LiteLLMUserTable>,
) -> Result<(), KeyQueryPlanError> {
    if let Some(user_id) = non_empty_text(row.get("user_id"))
        && let Some(user) = users.get(user_id)
    {
        row.insert(String::from("user"), user_document(user)?);
    }
    if let Some(user_id) = non_empty_text(row.get("created_by"))
        && let Some(user) = users.get(user_id)
    {
        let mut fields = BTreeMap::new();
        fields.insert(
            String::from("user_id"),
            JsonData::String(user.user_id.clone()),
        );
        fields.insert(
            String::from("user_email"),
            user.user_email
                .as_deref()
                .map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
        );
        fields.insert(
            String::from("user_alias"),
            user.user_alias
                .as_deref()
                .map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
        );
        row.insert(String::from("created_by_user"), JsonData::Object(fields));
    }
    Ok(())
}

// the row model prisma dumps carries columns betterlite reads and relations it never loads
fn user_document(user: &LiteLLMUserTable) -> Result<JsonData, KeyQueryPlanError> {
    let document = serde_json::to_string(user).map_err(KeyQueryPlanError::Row)?;
    let mut value: JsonData = serde_json::from_str(&document).map_err(KeyQueryPlanError::Row)?;
    let JsonData::Object(fields) = &mut value else {
        return Err(KeyQueryPlanError::RowObject);
    };
    for name in UNLOADED_USER_RELATIONS {
        fields.insert(String::from(name), JsonData::Null);
    }
    Ok(value)
}

fn non_empty_text(value: Option<&JsonData>) -> Option<&str> {
    let JsonData::String(text) = value? else {
        return None;
    };
    Some(text.as_str()).filter(|entry| !entry.is_empty())
}
