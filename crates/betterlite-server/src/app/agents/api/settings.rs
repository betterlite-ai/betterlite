use betterlite_config::types::Config;
use betterlite_server_mcp::agent_credentials::response::JwtAgentSettings;
use betterlite_server_mcp::agent_endpoints::identity_admin::issuers::IdentitySettings;

// The agents routes read these once at mount, so no request reads the config or the environment again.
#[must_use]
pub fn identity_settings(config: &Config) -> IdentitySettings {
    let sections = &config.sections;
    IdentitySettings {
        enable_jwt_auth: sections.auth_backend_dispatch.enable_jwt_auth.0,
        // LiteLLM reads litellm_jwtauth.issuers or (), so an absent list trusts no configured issuer
        issuers: sections
            .jwt_settings
            .routing
            .issuers
            .clone()
            .unwrap_or_default(),
        jwt_issuer: sections.jwt_verification.issuer.clone(),
        jwt_audience: sections.jwt_verification.audience.clone(),
        microsoft_tenant: sections.auth_context_sources.microsoft_tenant.clone(),
        microsoft_client_id: sections.auth_context_sources.microsoft_client_id.clone(),
    }
}

// _redact_sensitive_agent_fields sets jwt_auth_configured from enable_jwt_auth and litellm_jwtauth.agent_id_jwt_field.
#[must_use]
pub const fn jwt_agent_settings(config: &Config) -> JwtAgentSettings {
    let sections = &config.sections;
    JwtAgentSettings {
        enabled: sections.auth_backend_dispatch.enable_jwt_auth.0,
        agent_id_field_set: sections.jwt_settings.claims.agent_id_jwt_field.is_some(),
    }
}
