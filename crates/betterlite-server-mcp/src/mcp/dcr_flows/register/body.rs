use betterlite_config::sections::settings::JsonValue;
use betterlite_mcp::server_record::MCPServer;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

use crate::mcp::oauth_routes::ports::RegisterArgs;

const RELAY_GRANT_TYPES: [&str; 2] = ["authorization_code", "refresh_token"];
const RELAY_RESPONSE_TYPES: [&str; 1] = ["code"];

pub(super) fn with_client_redirect_uris(value: Json, client_facing: &[String]) -> Json {
    match value {
        Json::Object(mut fields) => {
            fields.insert(
                "redirect_uris".to_owned(),
                Json::List(
                    client_facing
                        .iter()
                        .map(|uri| Json::Text(uri.clone()))
                        .collect(),
                ),
            );
            Json::Object(fields)
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => value,
    }
}

pub(super) fn client_facing_redirect_uris(
    given: Option<&[String]>,
    current_redirect_uri: &str,
) -> Vec<String> {
    match given {
        Some(uris) if !uris.is_empty() => uris.to_vec(),
        Some(_) | None => vec![current_redirect_uri.to_owned()],
    }
}

pub(super) fn dummy_return(
    fallback_client_id: &str,
    server: &MCPServer,
    client_facing: &[String],
) -> Json {
    let client_id = if fallback_client_id.is_empty() {
        server
            .fields
            .server_name
            .as_deref()
            .map_or(Json::Null, |server_name| Json::Text(server_name.to_owned()))
    } else {
        Json::Text(fallback_client_id.to_owned())
    };
    let mut body = IndexMap::new();
    body.insert("client_id".to_owned(), client_id);
    body.insert("client_secret".to_owned(), Json::Text("dummy".to_owned()));
    body.insert(
        "redirect_uris".to_owned(),
        Json::List(
            client_facing
                .iter()
                .map(|uri| Json::Text(uri.clone()))
                .collect(),
        ),
    );
    Json::Object(body)
}

pub(super) fn registration_body(
    args: &RegisterArgs<'_>,
    current_redirect_uri: &str,
    client_facing: &[String],
    bridge_relay: bool,
) -> Json {
    let redirect_uris = if bridge_relay {
        client_facing.to_vec()
    } else {
        vec![current_redirect_uri.to_owned()]
    };
    let mut body = IndexMap::new();
    body.insert(
        "client_name".to_owned(),
        Json::Text(args.client_name.unwrap_or_default().to_owned()),
    );
    body.insert(
        "redirect_uris".to_owned(),
        Json::List(redirect_uris.into_iter().map(Json::Text).collect()),
    );
    body.insert(
        "grant_types".to_owned(),
        Json::List(wire_values(
            args.grant_types,
            bridge_relay,
            &RELAY_GRANT_TYPES,
        )),
    );
    body.insert(
        "response_types".to_owned(),
        Json::List(wire_values(
            args.response_types,
            bridge_relay,
            &RELAY_RESPONSE_TYPES,
        )),
    );
    body.insert(
        "token_endpoint_auth_method".to_owned(),
        Json::Text(auth_method(args.token_endpoint_auth_method, bridge_relay)),
    );
    Json::Object(body)
}

fn wire_values(given: Option<&[JsonValue]>, bridge_relay: bool, defaults: &[&str]) -> Vec<Json> {
    match given {
        Some(values) if !values.is_empty() => values
            .iter()
            .filter_map(|value| serde_json::from_value::<Json>(value.clone()).ok())
            .collect(),
        Some(_) | None if bridge_relay => defaults
            .iter()
            .map(|value| Json::Text((*value).to_owned()))
            .collect(),
        Some(_) | None => Vec::new(),
    }
}

fn auth_method(given: Option<&str>, bridge_relay: bool) -> String {
    match given {
        Some(method) if !method.is_empty() => method.to_owned(),
        Some(_) | None if bridge_relay => "none".to_owned(),
        Some(_) | None => String::new(),
    }
}
