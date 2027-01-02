use super::OperationError;
use axum::{body::Body, http::Request};
use betterlite_config::{
    loader::ConfigLoader, sections::deployment_construction::RouterConstruction,
};
use betterlite_server::{
    routing::auto_router_preview::fixtures::gateway,
    server::{chat_setup::chat_executor, inputs::StartupOutputs},
};
use rand::{SeedableRng as _, rngs::StdRng};
use std::{collections::BTreeMap, fmt::Display};
use tokio::runtime::Builder;
use tower::ServiceExt as _;

const CONFIG: &str = "
general_settings: {master_key: sk-preview}
model_list:
  - model_name: small
    litellm_params: {model: openai/gpt-4o-mini, api_key: sk-fixture}
";

fn invalid<E>(source: E) -> OperationError
where
    E: Display,
{
    OperationError::InvalidRequest {
        message: source.to_string(),
    }
}

pub(super) fn status(body: &str) -> Result<u16, OperationError> {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(invalid)?;
    runtime.block_on(async {
        let loader = ConfigLoader {
            lookup: BTreeMap::new(),
        };
        let config = loader.load(CONFIG).map_err(invalid)?;
        let random = StdRng::seed_from_u64(1);
        let chat = chat_executor(&config, &loader.lookup, random).map_err(invalid)?;
        let startup = StartupOutputs::in_memory(&chat.model_cost).map_err(invalid)?;
        let setup =
            startup
                .router
                .install_from_config(&config, false, RouterConstruction::default());
        if !setup.map_err(invalid)? {
            return Err(invalid("router already installed"));
        }
        let app = Box::pin(gateway(&config, chat, startup))
            .await
            .map_err(invalid)?;
        let request = Request::post("/auto_router/test_routing")
            .header("authorization", "Bearer sk-preview")
            .header("content-type", "application/json")
            .body(Body::from(body.to_owned()))
            .map_err(invalid)?;
        let response = app.oneshot(request).await.map_err(invalid)?;
        Ok(response.status().as_u16())
    })
}
