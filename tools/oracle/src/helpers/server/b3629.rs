use std::sync::Arc;

use betterlite_models::catalog::ModelCatalog;
use betterlite_models::resolution::CatalogTables;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_passthrough::pass_through_credentials::catalog_provider_resolver;
use betterlite_server_passthrough::passthrough_vertex_live::rewriter::{
    build_setup_rewriter, publisher_model_suffix,
};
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
                    ModelCatalog::default(),
                )));
                let rewriter =
                    build_setup_rewriter(project.clone(), location.clone(), None, providers);
                Ok(json!(rewriter(setup_model)))
            }
        }
    }
}
