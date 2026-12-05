use super::{
    AuthError, Headers, RawHeaders, should_strip_caller_auth, take_forwarded_authorization,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::mcp_stored_contracts::MCPAuth;
use betterlite_mcp::client_auth_headers::lookup::{ServerAuthHeaders, lookup_server_auth};
use betterlite_mcp::credentials::{AuthValue, strip_auth_scheme};
use betterlite_mcp::server_record::MCPServer;
use betterlite_mcp::server_utils::headers::merge_mcp_headers;
use secrecy::{ExposeSecret as _, SecretString};

pub struct OpenapiAuth {
    pub authorization: Option<SecretString>,
    pub forwarded: Option<Headers>,
    pub credential: Option<AuthValue>,
}

#[must_use]
pub fn format_byok_openapi_auth(server: &MCPServer, secret: &SecretString) -> SecretString {
    let scheme = match server.fields.auth_type {
        Some(MCPAuth::ApiKey) => "ApiKey",
        Some(MCPAuth::Basic) => "Basic",
        None
        | Some(
            MCPAuth::None
            | MCPAuth::BearerToken
            | MCPAuth::Authorization
            | MCPAuth::Token
            | MCPAuth::Oauth2
            | MCPAuth::AwsSigv4
            | MCPAuth::Oauth2TokenExchange
            | MCPAuth::Oauth2IdJag
            | MCPAuth::TruePassthrough
            | MCPAuth::OauthDelegate,
        ) => "Bearer",
    };
    SecretString::from(format!(
        "{scheme} {}",
        strip_auth_scheme(secret.expose_secret(), scheme)
    ))
}

pub fn openapi_forwarded_headers(
    server: &MCPServer,
    raw: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<Option<Headers>, AuthError> {
    let Some(names) = server
        .fields
        .extra_headers
        .as_ref()
        .filter(|names| !names.is_empty())
    else {
        return Ok(None);
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let strip = should_strip_caller_auth(server, raw, auth)?;
    let mut forwarded = Headers::new();
    for name in names {
        if strip && name.eq_ignore_ascii_case("authorization") {
            continue;
        }
        if let Some((_key, value)) = raw
            .iter()
            .rev()
            .find(|(key, _value)| key.eq_ignore_ascii_case(name))
        {
            forwarded.insert(name.clone(), value.clone());
        }
    }
    Ok((!forwarded.is_empty()).then_some(forwarded))
}

#[derive(Clone, Copy)]
pub enum ServerAuth<'headers> {
    ByAlias(&'headers ServerAuthHeaders),
    Selected(Option<&'headers AuthValue>),
}

pub fn resolve_openapi_tool_auth(
    server: &MCPServer,
    byok: Option<&SecretString>,
    per_server: ServerAuth<'_>,
    raw: &RawHeaders,
    auth: Option<&UserAPIKeyAuth>,
) -> Result<OpenapiAuth, AuthError> {
    let forwarded = openapi_forwarded_headers(server, raw, auth)?;
    let selected = match per_server {
        ServerAuth::ByAlias(headers) => lookup_server_auth(
            headers,
            server.fields.alias.as_deref(),
            server.fields.server_name.as_deref(),
            server.fields.access_groups.as_deref().unwrap_or_default(),
        )
        .cloned()
        .map(AuthValue::Headers),
        ServerAuth::Selected(value) => value.cloned(),
    };
    Ok(resolve_openapi_credential(
        server,
        byok,
        selected.as_ref(),
        forwarded,
    ))
}

#[must_use]
pub fn resolve_openapi_credential(
    server: &MCPServer,
    byok: Option<&SecretString>,
    selected: Option<&AuthValue>,
    forwarded: Option<Headers>,
) -> OpenapiAuth {
    let fallback = byok.filter(|value| !value.expose_secret().is_empty());
    let mut result = OpenapiAuth {
        authorization: fallback.map(|value| format_byok_openapi_auth(server, value)),
        forwarded,
        credential: fallback.cloned().map(AuthValue::Text),
    };
    match selected {
        Some(AuthValue::Headers(values)) => {
            let (authorization, extra) = take_forwarded_authorization(Some(values));
            result.forwarded = merge_headers(result.forwarded.as_ref(), extra.as_ref());
            if authorization.is_some() {
                result.authorization = authorization;
                result.credential = selected.cloned();
            } else {
                result.credential = byok.cloned().map(AuthValue::Text);
            }
        }
        Some(AuthValue::Text(value)) if !value.expose_secret().is_empty() => {
            result.authorization = Some(value.clone());
            result.credential = selected.cloned();
        }
        Some(AuthValue::Text(_)) | None => {}
    }
    result
}

fn merge_headers(forwarded: Option<&Headers>, extra: Option<&Headers>) -> Option<Headers> {
    let left = forwarded.map(|values| {
        values
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect()
    });
    let right = extra.map(|values| {
        values
            .iter()
            .map(|(name, value)| (name.clone(), value.expose_secret().to_owned()))
            .collect()
    });
    merge_mcp_headers(left.as_ref(), right.as_ref()).map(|values| {
        values
            .into_iter()
            .map(|(name, value)| (name, SecretString::from(value)))
            .collect()
    })
}

#[must_use]
pub fn passthrough_token(credential: Option<&AuthValue>) -> Option<SecretString> {
    match credential {
        Some(AuthValue::Text(value)) => (!value.expose_secret().is_empty()).then(|| value.clone()),
        Some(AuthValue::Headers(headers)) => headers
            .iter()
            .find(|(name, _value)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_name, value)| value.clone()),
        None => None,
    }
}
