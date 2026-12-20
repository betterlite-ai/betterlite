use std::collections::BTreeMap;

use betterlite_auth::jwt_key_resolution::ports::RegistrationIdentity;
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::groups::VirtualKeyFields;
use betterlite_config::sections::jwt_settings::records::UnregisteredClientBehavior;
use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Write {
    #[default]
    Ok,
    Unique,
    Fail,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Delete {
    #[default]
    Ok,
    Fail,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Scenario {
    pub(super) fields: Fields,
    pub(super) claims: Option<Value>,
    pub(super) database: Option<bool>,
    pub(super) managed_agent: Option<bool>,
    pub(super) mappings: Vec<Mapping>,
    pub(super) winner: Option<Mapping>,
    pub(super) cache: BTreeMap<String, String>,
    pub(super) identity: BTreeMap<String, KeyRow>,
    pub(super) validated: RegistrationIdentity,
    pub(super) mapping_write: Write,
    pub(super) delete_key: Delete,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Fields {
    pub(super) virtual_key_claim_field: Option<String>,
    pub(super) virtual_key_mapping_cache_ttl: Option<f64>,
    #[serde(rename = "unregistered_jwt_client_behavior")]
    pub(super) unregistered_behavior: Option<UnregisteredClientBehavior>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Mapping {
    pub(super) jwt_issuer: String,
    pub(super) jwt_claim_name: String,
    pub(super) jwt_claim_value: String,
    pub(super) token: String,
    pub(super) is_active: Option<bool>, // absent means active, as every fresh row is written
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct KeyRow {
    #[serde(rename = "user_id")]
    pub(super) user: Option<String>,
    #[serde(rename = "team_id")]
    pub(super) team: Option<String>,
    #[serde(rename = "org_id")]
    pub(super) org: Option<String>,
    #[serde(rename = "end_user_id")]
    pub(super) end_user: Option<String>,
}

pub(super) fn settings(fields: &Fields) -> Settings {
    Settings {
        virtual_keys: VirtualKeyFields {
            virtual_key_claim_field: fields.virtual_key_claim_field.clone(),
            virtual_key_mapping_cache_ttl: fields
                .virtual_key_mapping_cache_ttl
                .unwrap_or(300.0_f64),
            unregistered_client: fields
                .unregistered_behavior
                .unwrap_or(UnregisteredClientBehavior::FallbackTeamMapping),
        },
        // ast-grep-ignore: no-default-struct-update - Settings is twenty flattened groups and a scenario changes only the virtual-key one
        ..Settings::default()
    }
}

pub(super) fn key(hash: &str, row: &KeyRow) -> Result<UserAPIKeyAuth, AuthError> {
    let mut fields = BTreeMap::new();
    fields.insert("token".to_owned(), JsonData::String(hash.to_owned()));
    for (name, value) in [
        ("user_id", row.user.as_ref()),
        ("team_id", row.team.as_ref()),
        ("org_id", row.org.as_ref()),
        ("end_user_id", row.end_user.as_ref()),
    ] {
        if let Some(text) = value {
            fields.insert(name.to_owned(), JsonData::String(text.clone()));
        }
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields))
}

pub(super) const fn active(row: &Mapping) -> bool {
    match row.is_active {
        Some(active) => active,
        None => true,
    }
}
