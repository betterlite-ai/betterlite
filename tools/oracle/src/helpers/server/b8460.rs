mod probes;
mod tests;
mod wire;

use self::wire::{
    Forwarding, Input, Output, PlainHeaders, Tokens, expose_headers, wire_credential,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_mcp::credentials::AuthValue;
use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::mcp::upstream_auth::failures::spec_fail_closed;
use betterlite_server::mcp::upstream_auth::openapi::{
    OpenapiAuth, ServerAuth, format_byok_openapi_auth, passthrough_token, resolve_openapi_tool_auth,
};
use betterlite_server::mcp::upstream_auth::stdio::build_stdio_env;
use betterlite_server::mcp::upstream_auth::tokens::{
    extract_bearer_token, extract_subject_token, obo_retry_applies, obo_subject_token,
};
use betterlite_server::mcp::upstream_auth::{
    auth_is_admission_cred, caller_auth_fans_out, client_forwarded_auth_headers,
    consumes_caller_auth, has_explicit_admission_header, raw_header_value,
    should_strip_caller_auth, take_forwarded_authorization,
};
use secrecy::ExposeSecret as _;
use serde::Serialize;

pub(crate) struct Op;
impl Helper for Op {
    type Input = Input;
    fn run(input: &Input) -> HelperResult {
        let principal = input
            .auth
            .as_ref()
            .map(|record| {
                let fields = record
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
            })
            .transpose()
            .or_value_error()?;
        let answer = rules(input, principal.as_ref())?;
        Ok(serde_json::to_value(answer)?)
    }
}

fn rules(input: &Input, principal: Option<&UserAPIKeyAuth>) -> Result<Output, Box<HelperError>> {
    Ok(Output {
        materialized: probes::materialized(input.materialized.as_ref())?,
        failure: probes::failure(input.failure_status)?,
        strip: should_strip_caller_auth(&input.server, &input.headers, principal)
            .or_value_error()?,
        admission: auth_is_admission_cred(&input.headers, principal).or_value_error()?,
        explicit: has_explicit_admission_header(&input.headers),
        raw: raw_header_value(&input.headers, &input.header_name)
            .map(|secret| secret.expose_secret().to_owned()),
        forwarding: forwarding(input, principal)?,
        tokens: tokens(input, principal)?,
        consumes: consumes_caller_auth(&input.server),
        fanout: caller_auth_fans_out(&input.server, input.scope.as_deref()),
        stdio: expose_headers(build_stdio_env(&input.server, &input.headers).as_ref()),
        spec: spec_fail_closed(&input.server)
            .ok()
            .map(|spec| spec.is_some()),
    })
}

#[derive(Serialize)]
pub(super) struct Selected {
    authorization: Option<String>,
    forwarded: Option<PlainHeaders>,
    credential: Option<wire::Credential>,
    token: Option<String>,
}

fn selected_answer(
    input: &Input,
    principal: Option<&UserAPIKeyAuth>,
) -> Result<Selected, Box<HelperError>> {
    let selected = input.selected.as_ref().map(|value| match value {
        wire::SecretCredential::Text(token) => AuthValue::Text(token.clone()),
        wire::SecretCredential::Headers(headers) => AuthValue::Headers(headers.clone()),
    });
    let result = resolve_openapi_tool_auth(
        &input.server,
        input.byok.as_ref(),
        ServerAuth::Selected(selected.as_ref()),
        &input.headers,
        principal,
    )
    .or_value_error()?;
    Ok(Selected {
        authorization: result
            .authorization
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        forwarded: expose_headers(result.forwarded.as_ref()),
        credential: wire_credential(result.credential.as_ref()),
        token: passthrough_token(selected.as_ref())
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
    })
}

fn forwarding(
    input: &Input,
    principal: Option<&UserAPIKeyAuth>,
) -> Result<Forwarding, Box<HelperError>> {
    let (popped, rest) = take_forwarded_authorization(input.oauth2.as_ref());
    let openapi = resolve_openapi_tool_auth(
        &input.server,
        input.byok.as_ref(),
        ServerAuth::ByAlias(&input.per_server),
        &input.headers,
        principal,
    )
    .or_value_error()?;
    Ok(Forwarding {
        formatted: input.byok.as_ref().map(|value| {
            format_byok_openapi_auth(&input.server, value)
                .expose_secret()
                .to_owned()
        }),
        client: expose_headers(
            client_forwarded_auth_headers(
                &input.server,
                input.oauth2.as_ref(),
                &input.headers,
                principal,
            )
            .or_value_error()?
            .as_ref(),
        ),
        popped: (
            popped
                .as_ref()
                .map(|secret| secret.expose_secret().to_owned()),
            expose_headers(rest.as_ref()),
        ),
        openapi: openapi_wire(&openapi),
        selected: selected_answer(input, principal)?,
    })
}

fn tokens(input: &Input, principal: Option<&UserAPIKeyAuth>) -> Result<Tokens, Box<HelperError>> {
    Ok(Tokens {
        bearer: extract_bearer_token(input.oauth2.as_ref(), &input.headers)
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        subject: extract_subject_token(input.oauth2.as_ref(), &input.headers, principal)
            .or_value_error()?
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        obo: obo_subject_token(&input.server, &input.headers, principal)
            .or_value_error()?
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        retry: obo_retry_applies(&input.server, input.subject.as_ref()),
    })
}

fn openapi_wire(
    result: &OpenapiAuth,
) -> (
    Option<String>,
    Option<PlainHeaders>,
    Option<wire::Credential>,
) {
    (
        result
            .authorization
            .as_ref()
            .map(|secret| secret.expose_secret().to_owned()),
        expose_headers(result.forwarded.as_ref()),
        wire_credential(result.credential.as_ref()),
    )
}
