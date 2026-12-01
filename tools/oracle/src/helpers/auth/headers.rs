use std::collections::BTreeMap;

use betterlite_auth::auth_headers::credential::{self, CredentialHeaders, Selection};
use betterlite_auth::auth_headers::decode::TypedValue;
use betterlite_auth::auth_headers::public_route::{
    normalize_public_auth_route, requires_auth_despite_public,
};
use betterlite_config::sections::auth_headers::PassThroughEndpoint;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use secrecy::ExposeSecret as _;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    scenario: Scenario,
    route: String,
    headers: BTreeMap<String, String>,
    query_key: Option<String>,
    custom_key_header_name: Option<String>,
    pass_through_endpoints: Option<Vec<PassThroughEndpoint>>,
    server_root_path: String,
    metrics_required: bool,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Scenario {
    GetApiKey,
    CustomHeader,
    Select,
    PublicRoute,
}

pub(crate) struct Op;

fn credentials(headers: &CredentialHeaders) -> Value {
    json!({
        "api_key": headers
            .api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        "passed_in_key": headers
            .passed_in_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
    })
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let document = credential_document(input);
        respond(input, &document)
    }
}

fn credential_document(input: &Input) -> TypedValue {
    TypedValue {
        route: input.route.clone(),
        headers: input.headers.clone(),
        query_key: input.query_key.clone(),
        custom_key_header_name: input.custom_key_header_name.clone(),
        pass_through_endpoints: input.pass_through_endpoints.clone(),
        server_root_path: input.server_root_path.clone(),
        metrics_required: input.metrics_required,
    }
}

fn respond(input: &Input, document: &TypedValue) -> HelperResult {
    match input.scenario {
        Scenario::GetApiKey => Ok(credentials(&credential::get_api_key(
            &document.credential_input(),
        ))),
        Scenario::CustomHeader => {
            let name = input.custom_key_header_name.as_deref().unwrap_or_default();
            let key = credential::custom_key_header(&input.headers, name);
            Ok(json!({"api_key": key.expose_secret()}))
        }
        Scenario::Select => {
            let selection = credential::select(&document.credential_input()).map_err(|error| {
                Box::new(HelperError {
                    class: "CredentialError".to_owned(),
                    status: None,
                    error_type: None,
                    param: None,
                    code: None,
                    message: error.to_string(),
                })
            })?;
            Ok(match selection {
                Selection::Disabled => json!({"kind": "disabled", "api_key": null}),
                Selection::Credential(selected) => json!({
                    "kind": "credential",
                    "api_key": selected.as_ref().map(|key| key.expose_secret().to_owned()),
                }),
            })
        }
        Scenario::PublicRoute => Ok(json!({
            "normalized": normalize_public_auth_route(&input.route),
            "requires_auth": requires_auth_despite_public(&input.route, input.metrics_required),
        })),
    }
}
