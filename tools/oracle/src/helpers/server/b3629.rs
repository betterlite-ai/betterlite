use std::sync::Arc;

use betterlite_models::resolution::CatalogTables;
use betterlite_models::source::CatalogStore;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_passthrough::pass_through_credentials::catalog_provider_resolver;
use betterlite_server_passthrough::passthrough_vertex_live::rewriter::{
    build_setup_rewriter, publisher_model_suffix,
};
use betterlite_server_passthrough::passthrough_vertex_live::upstream::{
    live_target, upstream_headers,
};
use http::{HeaderMap, HeaderName, HeaderValue};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::json;

pub(crate) struct Op;

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    PublisherModelSuffix {
        model: String,
    },
    SetupRewriter {
        project: String,
        location: String,
        setup_model: String,
    },
    Upstream {
        vertex_project: String,
        vertex_location: String,
        token: String,
        headers: Vec<HeaderPair>,
    },
}

#[derive(Debug, Deserialize)]
pub(crate) struct HeaderPair {
    name: String,
    value: String,
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::PublisherModelSuffix { model } => Ok(json!(publisher_model_suffix(model))),
            Input::SetupRewriter {
                project,
                location,
                setup_model,
            } => {
                // the LiteLLM side runs with no router, so the provider lookup is never read
                let providers = catalog_provider_resolver(CatalogTables::new(Arc::new(
                    CatalogStore::default(),
                )));
                let rewriter =
                    build_setup_rewriter(project.clone(), location.clone(), None, providers);
                Ok(json!(rewriter(setup_model)))
            }
            // the LiteLLM side stubs the token call to return the case's token and the query project
            Input::Upstream {
                vertex_project,
                vertex_location,
                token,
                headers,
            } => {
                let mut client = HeaderMap::new();
                for pair in headers {
                    let name = HeaderName::from_bytes(pair.name.as_bytes()).or_value_error()?;
                    let value = HeaderValue::from_str(&pair.value).or_value_error()?;
                    client.append(name, value);
                }
                let target = live_target(vertex_location).or_value_error()?;
                let secret = SecretString::from(token.as_str());
                let sent = upstream_headers(&secret, vertex_project, &client);
                Ok(json!({"target": target, "headers": sent}))
            }
        }
    }
}
