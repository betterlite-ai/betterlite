use std::collections::BTreeMap;

use betterlite_auth::jwt_key_resolution::ports::RegistrationIdentity;
use betterlite_auth::resolved_key::auth::{AuthError, AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::groups::VirtualKeyFields;
use betterlite_config::sections::jwt_settings::records::{
    IssuerConfig, UnregisteredClientBehavior,
};
use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde_json::Value;

// unregistered_jwt_client_behavior, defaulting as LiteLLM_JWTAuth does
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Behavior {
    #[default]
    FallbackTeamMapping,
    Reject,
    AutoRegister,
}

// the mapping write the scenario scripts: a race conflict answers the unique-constraint branch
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(super) scenarios: Vec<Scenario>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scenario {
    #[serde(default)]
    pub(super) fields: Fields,
    // the verified claims _resolve_jwt_to_virtual_key receives
    #[serde(default)]
    pub(super) claims: Option<Value>,
    #[serde(default)]
    pub(super) database: Option<bool>,
    #[serde(default)]
    pub(super) managed_agent: Option<bool>,
    #[serde(default)]
    pub(super) mappings: Vec<Mapping>,
    // the mapping a concurrent request inserts between this request's miss and its own insert
    #[serde(default)]
    pub(super) winner: Option<Mapping>,
    #[serde(default)]
    pub(super) cache: BTreeMap<String, String>,
    #[serde(default)]
    pub(super) identity: BTreeMap<String, KeyRow>,
    #[serde(default)]
    pub(super) validated: Validated,
    #[serde(default)]
    pub(super) plaintext: Option<String>,
    #[serde(default)]
    pub(super) mapping_write: Write,
    #[serde(default)]
    pub(super) delete_key: Delete,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Fields {
    pub(super) virtual_key_claim_field: Option<String>,
    pub(super) virtual_key_mapping_cache_ttl: Option<f64>,
    pub(super) unregistered_jwt_client_behavior: Option<Behavior>,
    pub(super) issuers: Option<Vec<Issuer>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Issuer {
    pub(super) issuer: String,
    pub(super) virtual_key_claim_field: Option<String>,
    pub(super) unregistered_jwt_client_behavior: Option<Behavior>,
}

// one row of "LiteLLM_JWTKeyMapping"; an absent is_active keeps the true every fresh row is written with
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Mapping {
    pub(super) jwt_issuer: String,
    pub(super) jwt_claim_name: String,
    pub(super) jwt_claim_value: String,
    pub(super) token: String,
    pub(super) is_active: Option<bool>,
}

// the key row IdentityStore.resolve reads; an absent token is the map's hash
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct KeyRow {
    pub(super) token: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) org_id: Option<String>,
    pub(super) end_user_id: Option<String>,
}

// the identity JWTAuthManager.auth_builder validated before auto-registration
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(super) struct Validated {
    pub(super) team_id: Option<String>,
    pub(super) user_id: Option<String>,
    pub(super) org_id: Option<String>,
    pub(super) end_user_id: Option<String>,
    pub(super) agent_id: Option<String>,
}

impl Validated {
    pub(super) fn identity(&self) -> RegistrationIdentity {
        RegistrationIdentity {
            team_id: self.team_id.clone(),
            user_id: self.user_id.clone(),
            org_id: self.org_id.clone(),
            end_user_id: self.end_user_id.clone(),
            agent_id: self.agent_id.clone(),
        }
    }
}

pub(super) fn settings(fields: &Fields) -> Settings {
    let mut settings = Settings::default();
    settings.virtual_keys = VirtualKeyFields {
        virtual_key_claim_field: fields.virtual_key_claim_field.clone(),
        virtual_key_mapping_cache_ttl: fields.virtual_key_mapping_cache_ttl.unwrap_or(300.0_f64),
        unregistered_client: behavior(
            fields
                .unregistered_jwt_client_behavior
                .unwrap_or_default(),
        ),
    };
    settings.routing.issuers = fields
        .issuers
        .as_ref()
        .map(|issuers| issuers.iter().map(issuer).collect());
    settings
}

fn issuer(configured: &Issuer) -> IssuerConfig {
    IssuerConfig {
        issuer: configured.issuer.clone(),
        jwks_url: None,
        audience: None,
        disable_audience_validation: false,
        user_id_jwt_field: None,
        user_email_jwt_field: None,
        team_id_jwt_field: None,
        team_ids_jwt_field: None,
        org_id_jwt_field: None,
        end_user_id_jwt_field: None,
        virtual_key_claim_field: configured.virtual_key_claim_field.clone(),
        unregistered_client: configured
            .unregistered_jwt_client_behavior
            .map(behavior),
    }
}

const fn behavior(configured: Behavior) -> UnregisteredClientBehavior {
    match configured {
        Behavior::FallbackTeamMapping => UnregisteredClientBehavior::FallbackTeamMapping,
        Behavior::Reject => UnregisteredClientBehavior::Reject,
        Behavior::AutoRegister => UnregisteredClientBehavior::AutoRegister,
    }
}

pub(super) fn key(hash: &str, row: &KeyRow) -> Result<UserAPIKeyAuth, AuthError> {
    let mut fields = BTreeMap::new();
    let token = row.token.as_deref().unwrap_or(hash);
    fields.insert("token".to_owned(), JsonData::String(token.to_owned()));
    for (name, value) in [
        ("user_id", row.user_id.as_ref()),
        ("team_id", row.team_id.as_ref()),
        ("org_id", row.org_id.as_ref()),
        ("end_user_id", row.end_user_id.as_ref()),
    ] {
        if let Some(value) = value {
            fields.insert(name.to_owned(), JsonData::String(value.clone()));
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
