mod body;

use std::collections::BTreeMap;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use betterlite_config::sections::settings::JsonValue as ConfigJson;
use betterlite_core::api::request_body::JsonObject as BodyObject;
use betterlite_db::mcp_stored_contracts::JsonValue as StoredJson;
use betterlite_mcp::gateway_dcr::ports::{LookupConsentTeams, LookupServerReachability};
use betterlite_mcp::gateway_dcr::registration::{Registration, register_aggregate_client};
use betterlite_mcp::gateway_dcr::single_use::ClaimBackend;
use betterlite_mcp::server_record::MCPServer;
use chrono::Utc;
use serde::Serialize;

use self::body::{MAX_BODY_BYTES, read_json_body, redirect_uris_supplied, stored_value};
use super::find_server;
use super::ports::{CredentialRead, RedirectTrust, SessionReader};
use super::reply::{self, QueryValues, non_empty};
use super::{BrowserState, OauthBrowser, OauthBrowserError};
use crate::mcp::oauth_routes::ports::{FlowReply, OauthFlows, RegisterArgs, RequestParts};

const NO_TYPES: &[ConfigJson] = &[];

struct RegisterFields<'body> {
    client_name: Option<&'body str>,
    grant_types: Option<&'body [ConfigJson]>,
    response_types: Option<&'body [ConfigJson]>,
    token_endpoint_auth_method: Option<&'body str>,
    client_redirect_uris: Option<Vec<String>>,
}

#[derive(Serialize)]
struct DummyClient {
    client_id: String,
    client_secret: &'static str,
    redirect_uris: Vec<String>,
}

// mcp_register: no auth, the body's defaults, then the aggregate DCR, single-server or named branches
pub(crate) async fn register_endpoint<
    Flows,
    Guard,
    Teams,
    Reach,
    Sessions,
    Redirects,
    Credentials,
>(
    State(browser): BrowserState<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    page: Option<Path<String>>,
    request: Request,
) -> Result<Response, OauthBrowserError>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, MAX_BODY_BYTES)
        .await
        .map_err(|_error| OauthBrowserError::BodyTooLarge)?;
    let context = reply::request_context(&parts, &browser.trusted_network);
    let snapshot = &context.snapshot;
    let data = read_json_body(snapshot, &bytes).map_err(OauthBrowserError::Body)?;
    let redirect_uris = browser
        .flows
        .client_supplied_redirect_uris(data.get("redirect_uris"));
    let values = QueryValues::read(snapshot);
    // FastAPI binds mcp_server_name from the query on the root route; a path name wins over it
    let page_name = page.as_ref().map(|Path(name)| name.as_str());
    let server_name = page_name.or_else(|| values.text("mcp_server_name"));
    let Some(name) = non_empty(server_name) else {
        return root_register(&browser, snapshot, &data, redirect_uris).await;
    };
    let client_ip = snapshot.client_ip.as_deref();
    let Some(server) = find_server(&browser.registry, Some(name), false, client_ip).await else {
        return Ok(dummy_reply(&browser, snapshot, server_name, redirect_uris));
    };
    let fields = register_fields(&data, redirect_uris)?;
    let reply_value = register_with_server(&browser, snapshot, &server, &fields, name).await?;
    Ok(reply::flow_response(reply_value))
}

async fn root_register<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    snapshot: &RequestParts,
    data: &BodyObject,
    redirect_uris: Option<Vec<String>>,
) -> Result<Response, OauthBrowserError>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    if redirect_uris_supplied(data.get("redirect_uris")) {
        let stored: BTreeMap<String, StoredJson> = data
            .iter()
            .map(|(field, value)| (field.clone(), stored_value(value)))
            .collect();
        let now = browser.clock.now().with_timezone(&Utc);
        return Ok(
            match register_aggregate_client(
                &stored,
                browser.token_exchange_available,
                now,
                &browser.cipher,
                &browser.native_callbacks,
            ) {
                Registration::Registered(client) => {
                    (StatusCode::CREATED, Json(client)).into_response()
                }
                Registration::Refused(error) => reply::oauth_error_response(&error),
            },
        );
    }
    let client_ip = snapshot.client_ip.as_deref();
    let Some(server) = find_server(&browser.registry, None, true, client_ip).await else {
        return Ok(dummy_reply(browser, snapshot, None, redirect_uris));
    };
    let fallback = non_empty(server.fields.server_name.as_deref()).unwrap_or(&server.fields.name);
    let fields = register_fields(data, redirect_uris)?;
    let reply_value = register_with_server(browser, snapshot, &server, &fields, fallback).await?;
    Ok(reply::flow_response(reply_value))
}

async fn register_with_server<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    request: &RequestParts,
    server: &MCPServer,
    fields: &RegisterFields<'_>,
    fallback_client_id: &str,
) -> Result<FlowReply, OauthBrowserError>
where
    Flows: OauthFlows + 'static,
    Guard: ClaimBackend + 'static,
    Teams: LookupConsentTeams + 'static,
    Reach: LookupServerReachability + 'static,
    Sessions: SessionReader + 'static,
    Redirects: RedirectTrust + 'static,
    Credentials: CredentialRead + 'static,
{
    browser
        .flows
        .register_client_with_server(RegisterArgs {
            request,
            server,
            client_name: fields.client_name,
            grant_types: fields.grant_types,
            response_types: fields.response_types,
            token_endpoint_auth_method: fields.token_endpoint_auth_method,
            fallback_client_id,
            persist_credentials: false,
            client_redirect_uris: fields.client_redirect_uris.as_deref(),
        })
        .await
        .map_err(|error| OauthBrowserError::Flow(Box::new(error)))
}

fn register_fields(
    data: &BodyObject,
    client_redirect_uris: Option<Vec<String>>,
) -> Result<RegisterFields<'_>, OauthBrowserError> {
    Ok(RegisterFields {
        client_name: body_field(
            data,
            "client_name",
            "a string",
            Some(""),
            ConfigJson::as_str,
        )?,
        grant_types: body_field(data, "grant_types", "a list", Some(NO_TYPES), |value| {
            value.as_array().map(Vec::as_slice)
        })?,
        response_types: body_field(data, "response_types", "a list", Some(NO_TYPES), |value| {
            value.as_array().map(Vec::as_slice)
        })?,
        token_endpoint_auth_method: body_field(
            data,
            "token_endpoint_auth_method",
            "a string",
            Some(""),
            ConfigJson::as_str,
        )?,
        client_redirect_uris,
    })
}

// data.get(field, default): an absent key takes the default, an explicit null stays null
fn body_field<'body, T, Convert>(
    data: &'body BodyObject,
    field: &'static str,
    expected: &'static str,
    default: Option<T>,
    convert: Convert,
) -> Result<Option<T>, OauthBrowserError>
where
    Convert: Fn(&'body ConfigJson) -> Option<T>,
{
    let Some(value) = data.get(field) else {
        return Ok(default);
    };
    if value.is_null() {
        return Ok(None);
    }
    convert(value).map_or_else(
        || Err(OauthBrowserError::WrongType { field, expected }),
        |converted| Ok(Some(converted)),
    )
}

fn dummy_reply<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>(
    browser: &OauthBrowser<Flows, Guard, Teams, Reach, Sessions, Redirects, Credentials>,
    snapshot: &RequestParts,
    server_name: Option<&str>,
    client_redirect_uris: Option<Vec<String>>,
) -> Response
where
    Flows: OauthFlows,
{
    let client_id = non_empty(server_name).unwrap_or("dummy_client").to_owned();
    let redirect_uris = match client_redirect_uris {
        Some(uris) if !uris.is_empty() => uris,
        Some(_) | None => vec![format!(
            "{}/callback",
            browser.flows.request_base_url(snapshot)
        )],
    };
    let body = DummyClient {
        client_id,
        client_secret: "dummy",
        redirect_uris,
    };
    Json(body).into_response()
}

mod tests;
