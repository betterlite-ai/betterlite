use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_settings::groups::{RoutingFields, SyncFields};
use betterlite_config::sections::jwt_settings::records::{RoleMap, UserRole as ConfiguredRole};
use betterlite_db::identity_rows::end_user::LiteLLMEndUserTable;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::LiteLLMTeamTable;

use crate::jwt_claims::claims::JwtClaims;
use crate::jwt_claims::settings::JwtAuthSettings;

// Rows decode from JSON so a fixture names only the columns its test reads.
#[must_use]
pub fn user_row(text: &str) -> LiteLLMUserTable {
    serde_json::from_str(text).expect("the user fixture decodes")
}

#[must_use]
pub fn team_row(text: &str) -> LiteLLMTeamTable {
    serde_json::from_str(text).expect("the team fixture decodes")
}

#[must_use]
pub fn membership_row(text: &str) -> LiteLLMTeamMembership {
    serde_json::from_str(text).expect("the membership fixture decodes")
}

#[must_use]
pub fn end_user_row(text: &str) -> LiteLLMEndUserTable {
    serde_json::from_str(text).expect("the end-user fixture decodes")
}

#[must_use]
pub fn organization_row(organization_id: &str) -> String {
    format!(
        r#"{{"organization_id":"{organization_id}","budget_id":"budget-1","created_by":"admin","updated_by":"admin"}}"#
    )
}

#[must_use]
pub fn jwt_auth_settings(text: &str) -> JwtAuthSettings {
    serde_json::from_str(text).expect("the JWT auth settings decode")
}

#[must_use]
pub fn claims<'auth>(text: &str, settings: &'auth JwtAuthSettings) -> JwtClaims<'auth> {
    JwtClaims {
        claims: serde_json::from_str(text).expect("the claim document is valid JSON"),
        settings,
        trusted_issuers: &[],
    }
}

// B869's settings as the stage sees them: both flags off, an optional role map and a test's own edits.
#[must_use]
pub fn jwt_settings(role_map: Option<Vec<RoleMap>>) -> Settings {
    Settings {
        sync: SyncFields {
            jwt_litellm_role_map: role_map,
            sync_user_role_and_teams: false,
        },
        routing: RoutingFields {
            routing_overrides: None,
            team_claim_fallback: false,
            fallback_to_db_teams: false,
            issuers: None,
        },
        // ast-grep-ignore: no-default-struct-update - only the two flags matter to these tests
        ..Settings::default()
    }
}

#[must_use]
pub fn role_map(jwt_role: &str, litellm_role: ConfiguredRole) -> RoleMap {
    RoleMap {
        jwt_role: jwt_role.to_owned(),
        litellm_role,
    }
}
