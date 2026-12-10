use serde::Deserialize;
use serde_json::{Value, json};

use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::groups::{RbacFields, RoutingFields, SyncFields};
use betterlite_config::sections::jwt_settings::records::RoleMap;

// The one LiteLLM_JWTAuth object a case configures, read through the two settings types betterlite splits it into.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Fields {
    pub team_id_jwt_field: Option<String>,
    pub team_ids_jwt_field: Option<String>,
    pub team_id_default: Option<String>,
    pub team_alias_jwt_field: Option<String>,
    pub org_id_jwt_field: Option<String>,
    pub org_alias_jwt_field: Option<String>,
    pub user_id_jwt_field: Option<String>,
    pub user_email_jwt_field: Option<String>,
    pub user_allowed_email_domain: Option<String>,
    pub user_id_upsert: Option<bool>,
    pub end_user_id_jwt_field: Option<String>,
    pub agent_id_jwt_field: Option<String>,
    pub object_id_jwt_field: Option<String>,
    pub roles_jwt_field: Option<String>,
    pub jwt_litellm_role_map: Option<Vec<RoleMap>>,
    pub sync_user_role_and_teams: Option<bool>,
    pub fallback_to_db_teams: Option<bool>,
}

impl Fields {
    // B760's claim readers take JwtAuthSettings: every claim-path field, and no sync setting.
    pub(crate) fn auth_settings(&self) -> JwtAuthSettings {
        JwtAuthSettings {
            team_id_jwt_field: self.team_id_jwt_field.clone(),
            team_ids_jwt_field: self.team_ids_jwt_field.clone(),
            team_id_default: self.team_id_default.clone(),
            team_alias_jwt_field: self.team_alias_jwt_field.clone(),
            org_id_jwt_field: self.org_id_jwt_field.clone(),
            org_alias_jwt_field: self.org_alias_jwt_field.clone(),
            user_id_jwt_field: self.user_id_jwt_field.clone(),
            user_email_jwt_field: self.user_email_jwt_field.clone(),
            user_allowed_email_domain: self.user_allowed_email_domain.clone(),
            user_id_upsert: self.user_id_upsert.unwrap_or_default(),
            end_user_id_jwt_field: self.end_user_id_jwt_field.clone(),
            agent_id_jwt_field: self.agent_id_jwt_field.clone(),
            object_id_jwt_field: self.object_id_jwt_field.clone(),
        }
    }

    // B869's sync settings live in three groups of the parsed section, not beside the claim readers.
    pub(crate) fn settings(&self) -> Settings {
        let sync = SyncFields {
            jwt_litellm_role_map: self.jwt_litellm_role_map.clone(),
            sync_user_role_and_teams: self.sync_user_role_and_teams.unwrap_or_default(),
        };
        let rbac = RbacFields {
            roles_jwt_field: self.roles_jwt_field.clone(),
            // ast-grep-ignore: no-default-struct-update - only roles_jwt_field matters here
            ..RbacFields::default()
        };
        let routing = RoutingFields {
            fallback_to_db_teams: self.fallback_to_db_teams.unwrap_or_default(),
            // ast-grep-ignore: no-default-struct-update - only fallback_to_db_teams matters here
            ..RoutingFields::default()
        };
        Settings {
            sync,
            rbac,
            routing,
            // ast-grep-ignore: no-default-struct-update - only the sync, rbac and routing groups matter here
            ..Settings::default()
        }
    }
}

// The stage request B891 builds for the JWT provisioning run.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Request {
    pub team_id: Option<String>,
    pub user_id_upsert: Option<bool>,
}

// What the scripted team_member_add service answers: success, the already-a-member exception, or another failure.
#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MemberAdd {
    #[default]
    Ok,
    Duplicate,
    Fail,
}

// One provisioning run: the configured section, the token, and the rows and effects the fakes answer with.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scenario {
    #[serde(default)]
    pub fields: Fields,
    #[serde(default = "default_claims")]
    pub claims: Value,
    #[serde(default)]
    pub request: Request,
    #[serde(default)]
    pub user: Option<Value>,
    #[serde(default)]
    pub org: Option<Value>,
    #[serde(default)]
    pub membership: Option<Value>,
    #[serde(default)]
    pub end_user: Option<Value>,
    #[serde(default)]
    pub team: Option<Value>,
    #[serde(default = "default_database")]
    pub database: bool,
    #[serde(default = "default_cache_ttl")]
    pub cache_ttl: f64,
    #[serde(default)]
    pub member_add: MemberAdd,
}

fn default_claims() -> Value {
    json!({})
}

const fn default_database() -> bool {
    true
}

const fn default_cache_ttl() -> f64 {
    60.0_f64
}
