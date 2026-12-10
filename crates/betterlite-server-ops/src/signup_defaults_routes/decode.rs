use betterlite_auth::management_routes::key_routes::KEY_ENUM;
use betterlite_auth::sso_types::records::DefaultTeamSsoParams;
use betterlite_server_base::key_fields::values::Amount;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, serde_as};
use thiserror::Error;

use super::user_defaults::DefaultInternalUserParams;

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SignupKind {
    User,
    Team,
}

#[derive(Clone, Debug, Serialize)]
#[serde(untagged)]
pub enum SignupDefaults {
    User(DefaultInternalUserParams),
    Team(DefaultTeamSsoParams),
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("{field}: invalid signup defaults")]
    Json {
        field: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("team_member_permissions contains an unsupported route: {0}")]
    Permission(String),
    #[error("signup defaults exceed the body limit")]
    TooLarge,
}

pub fn decode_signup_defaults(
    bytes: &[u8],
    kind: SignupKind,
) -> Result<SignupDefaults, DecodeError> {
    if bytes.len() > 1_048_576 {
        return Err(DecodeError::TooLarge);
    }
    match kind {
        SignupKind::User => decode(bytes).map(SignupDefaults::User),
        SignupKind::Team => {
            let raw: TeamInput = decode(bytes)?;
            if let Some(permissions) = &raw.team_member_permissions {
                for permission in permissions {
                    if !KEY_ENUM.iter().any(|route| route.value() == permission) {
                        return Err(DecodeError::Permission(permission.clone()));
                    }
                }
            }
            Ok(SignupDefaults::Team(DefaultTeamSsoParams {
                models: raw.models,
                max_budget: raw.max_budget.map(|amount| amount.0),
                budget_duration: raw.budget_duration,
                tpm_limit: raw.tpm_limit,
                rpm_limit: raw.rpm_limit,
                team_member_permissions: raw.team_member_permissions,
                organization_id: raw.organization_id,
            }))
        }
    }
}

#[serde_as]
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TeamInput {
    #[serde_as(as = "DefaultOnNull")]
    models: Vec<String>,
    max_budget: Option<Amount>,
    budget_duration: Option<String>,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    team_member_permissions: Option<Vec<String>>,
    organization_id: Option<String>,
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, DecodeError> {
    let mut deserializer = serde_json::Deserializer::from_slice(bytes);
    let decoded =
        serde_path_to_error::deserialize(&mut deserializer).map_err(|error| DecodeError::Json {
            field: error.path().to_string(),
            source: error.into_inner(),
        })?;
    deserializer.end().map_err(|source| DecodeError::Json {
        field: "body".to_owned(),
        source,
    })?;
    Ok(decoded)
}
