mod probes;
mod tests;
mod wire;

use self::wire::{
    Forwarding, Input, Openapi, Output, Principal, Tokens, expose_headers, wire_credential,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::credentials::AuthValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_mcp::mcp::upstream_auth::failures::spec_fail_closed;
use betterlite_server_mcp::mcp::upstream_auth::openapi::{
    ServerAuth, format_byok_openapi_auth, passthrough_token, resolve_openapi_tool_auth,
};
use betterlite_server_mcp::mcp::upstream_auth::stdio::build_stdio_env;
use betterlite_server_mcp::mcp::upstream_auth::tokens::{
    extract_bearer_token, extract_subject_token, obo_retry_applies, obo_subject_token,
};
use betterlite_server_mcp::mcp::upstream_auth::{
    Headers, RawHeaders, auth_is_admission_cred, caller_auth_fans_out,
    client_forwarded_auth_headers, consumes_caller_auth, has_explicit_admission_header,
    raw_header_value, should_strip_caller_auth, take_forwarded_authorization,
};
use secrecy::ExposeSecret as _;

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let admitted = admitted_principal(input.auth.as_ref())?;
        let principal = admitted.as_ref();
        let answer = Output {
            materialized: probes::materialized(input.materialized.as_ref())?,
            failure: probes::failure(input.failure_status)?,
            strip: should_strip_caller_auth(&input.server, &input.headers, principal)
                .or_value_error()?,
            admission: auth_is_admission_cred(&input.headers, principal).or_value_error()?,
            explicit: has_explicit_admission_header(&input.headers),
            raw: raw_header_value(&input.headers, &input.header_name)
                .map(|secret| secret.expose_secret().to_owned()),
            formatted: input.byok.as_ref().map(|value| {
                format_byok_openapi_auth(&input.server, value)
                    .expose_secret()
                    .to_owned()
            }),
            forwarding: forwarding(input, principal)?,
            tokens: tokens(
                input.oauth2.as_ref(),
                &input.headers,
                principal,
                &input.server,
            )?,
            retry: obo_retry_applies(&input.server, input.subject.as_ref()),
            consumes: consumes_caller_auth(&input.server),
            fanout: caller_auth_fans_out(&input.server, input.scope.as_deref()),
            stdio: build_stdio_env(&input.server, &input.headers)
                .as_ref()
                .map(expose_headers),
            spec: spec_fail_closed(&input.server)
                .ok()
                .map(|spec| spec.is_some()),
        };
        Ok(serde_json::to_value(answer)?)
    }
}

fn admitted_principal(
    record: Option<&Principal>,
) -> Result<Option<UserAPIKeyAuth>, Box<HelperError>> {
    let Some(principal) = record else {
        return Ok(None);
    };
    let fields = principal
        .api_key
        .as_ref()
        .map(|key| {
            (
                "api_key".to_owned(),
                JsonData::String(key.expose_secret().to_owned()),
            )
        })
        .into_iter()
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields))
        .map(Some)
        .or_value_error()
}

fn forwarding(
    input: &Input,
    principal: Option<&UserAPIKeyAuth>,
) -> Result<Forwarding, Box<HelperError>> {
    let selected = input.selected.as_ref().map(|value| match value {
        wire::SecretCredential::Text(token) => AuthValue::Text(token.clone()),
        wire::SecretCredential::Headers(headers) => AuthValue::Headers(headers.clone()),
    });
    let alias_auth = auth_answer(input, principal, ServerAuth::ByAlias(&input.per_server))?;
    let selected_auth = auth_answer(input, principal, ServerAuth::Selected(selected.as_ref()))?;
    let (popped, rest) = take_forwarded_authorization(input.oauth2.as_ref());
    Ok(Forwarding {
        client: client_forwarded_auth_headers(
            &input.server,
            input.oauth2.as_ref(),
            &input.headers,
            principal,
        )
        .or_value_error()?
        .as_ref()
        .map(expose_headers),
        popped: (
            popped
                .as_ref()
                .map(|secret| secret.expose_secret().to_owned()),
            rest.as_ref().map(expose_headers),
        ),
        openapi: alias_auth,
        selected: (
            selected_auth,
            passthrough_token(selected.as_ref())
                .as_ref()
                .map(|secret| secret.expose_secret().to_owned()),
        ),
    })
}

fn tokens(
    oauth2: Option<&Headers>,
    headers: &RawHeaders,
    principal: Option<&UserAPIKeyAuth>,
    server: &MCPServer,
) -> Result<Tokens, Box<HelperError>> {
    let extracted = [
        extract_bearer_token(oauth2, headers),
        extract_subject_token(oauth2, headers, principal).or_value_error()?,
        obo_subject_token(server, headers, principal).or_value_error()?,
    ];
    let [bearer, subject, obo] =
        extracted.map(|value| value.map(|secret| secret.expose_secret().to_owned()));
    Ok(Tokens {
        bearer,
        subject,
        obo,
    })
}

fn auth_answer(
    input: &Input,
    principal: Option<&UserAPIKeyAuth>,
    selected: ServerAuth<'_>,
) -> Result<Openapi, Box<HelperError>> {
    let result = resolve_openapi_tool_auth(
        &input.server,
        input.byok.as_ref(),
        selected,
        &input.headers,
        principal,
    )
    .or_value_error()?;
    Ok((
        result
            .authorization
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        result.forwarded.as_ref().map(expose_headers),
        result.credential.as_ref().map(wire_credential),
    ))
}
