use betterlite_auth::jwt_claims::settings::JwtAuthSettings;
use betterlite_config::sections::jwt_settings::Settings;

// The typed claim names and trusted issuers one request reads, built from the jwt_settings section.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaimSettings {
    pub auth: JwtAuthSettings,
    pub trusted_issuers: Vec<String>,
}

impl ClaimSettings {
    #[must_use]
    pub fn from_config(settings: &Settings) -> Self {
        let claims = &settings.claims;
        Self {
            auth: JwtAuthSettings {
                team_id_jwt_field: settings.teams.team_id_jwt_field.clone(),
                team_ids_jwt_field: settings.teams.team_ids_jwt_field.clone(),
                team_id_default: settings.teams.team_id_default.clone(),
                team_alias_jwt_field: settings.teams.team_alias_jwt_field.clone(),
                org_id_jwt_field: claims.org_id_jwt_field.clone(),
                org_alias_jwt_field: claims.org_alias_jwt_field.clone(),
                user_id_jwt_field: claims.user_id_jwt_field.clone(),
                user_email_jwt_field: claims.user_email_jwt_field.clone(),
                user_allowed_email_domain: claims.user_allowed_email_domain.clone(),
                user_id_upsert: claims.user_id_upsert,
                end_user_id_jwt_field: claims.end_user_id_jwt_field.clone(),
                agent_id_jwt_field: claims.agent_id_jwt_field.clone(),
                object_id_jwt_field: settings.rbac.object_id_jwt_field.clone(),
            },
            trusted_issuers: settings
                .routing
                .issuers
                .iter()
                .flatten()
                .map(|issuer| issuer.issuer.clone())
                .collect(),
        }
    }
}
