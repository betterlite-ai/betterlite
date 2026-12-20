use std::collections::BTreeMap;

use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct SsoFieldSchema {
    pub description: &'static str,
    #[serde(rename = "type")]
    pub kind: &'static str,
}

#[derive(Debug, Serialize)]
pub struct SsoFieldSchemaRoot {
    pub description: &'static str,
    pub properties: BTreeMap<String, SsoFieldSchema>,
}

const ROOT_DESCRIPTION: &str = "Configuration for SSO environment variables and settings";

// _root_schema(SSOConfig) with each property's raw type and the "string" fallback for pydantic's unions.
const SSO_FIELDS: [(&str, &str); 20] = [
    (
        "google_client_id",
        "Google OAuth Client ID for SSO authentication",
    ),
    (
        "google_client_secret",
        "Google OAuth Client Secret for SSO authentication",
    ),
    (
        "microsoft_client_id",
        "Microsoft OAuth Client ID for SSO authentication",
    ),
    (
        "microsoft_client_secret",
        "Microsoft OAuth Client Secret for SSO authentication",
    ),
    (
        "microsoft_tenant",
        "Microsoft Azure Tenant ID for SSO authentication",
    ),
    (
        "generic_client_id",
        "Generic OAuth Client ID for SSO authentication (used for Okta and other providers)",
    ),
    (
        "generic_client_secret",
        "Generic OAuth Client Secret for SSO authentication",
    ),
    (
        "generic_authorization_endpoint",
        "Authorization endpoint URL for generic OAuth provider",
    ),
    (
        "generic_token_endpoint",
        "Token endpoint URL for generic OAuth provider",
    ),
    (
        "generic_userinfo_endpoint",
        "User info endpoint URL for generic OAuth provider",
    ),
    (
        "generic_scope",
        "Space-separated OAuth scopes requested from the generic provider, e.g. 'openid email profile'",
    ),
    (
        "saml_idp_metadata_url",
        "URL of the SAML IdP metadata to fetch and parse for SSO authentication",
    ),
    (
        "saml_idp_metadata_xml",
        "Inline SAML IdP metadata XML, used when a metadata URL is not available",
    ),
    (
        "saml_sp_entity_id",
        "SAML Service Provider entityID; defaults to the proxy's /sso/saml/metadata URL",
    ),
    (
        "saml_allow_unsolicited",
        "'true' to accept IdP-initiated (unsolicited) SAML responses, which cannot be browser-bound against login CSRF",
    ),
    (
        "proxy_base_url",
        "Base URL of the proxy server for SSO redirects",
    ),
    ("user_email", "Email of the proxy admin user"),
    ("ui_access_mode", "Access mode for the UI"),
    (
        "role_mappings",
        "Configuration for mapping SSO groups to LiteLLM roles based on group claims in the SSO token",
    ),
    (
        "team_mappings",
        "Configuration for mapping SSO JWT fields to team IDs. Takes precedence over config file settings.",
    ),
];

#[must_use]
pub fn sso_field_schema() -> SsoFieldSchemaRoot {
    let properties = SSO_FIELDS
        .iter()
        .map(|(name, description)| {
            (
                (*name).to_owned(),
                SsoFieldSchema {
                    description,
                    kind: "string",
                },
            )
        })
        .collect();
    SsoFieldSchemaRoot {
        description: ROOT_DESCRIPTION,
        properties,
    }
}
