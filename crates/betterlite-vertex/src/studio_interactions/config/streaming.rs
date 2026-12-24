use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_core::api::interactions::contract::records::InteractionsLogging;
use betterlite_core::api::interactions::streaming::async_iterator::InteractionsStreamIterator;
use betterlite_core::api::interactions::streaming::base::ChunkTransform;
use betterlite_core::api::interactions::streaming::call_logging::CallStreamLogging;
use betterlite_core::api::interactions::streaming::records::{
    InteractionsApiBase, InteractionsStreamSetup, SharedApiBase,
};
use betterlite_core::api::interactions::streaming::response::InteractionBufferedResponse;
use betterlite_core::api::interactions::streaming::sync_iterator::SyncInteractionsStreamIterator;
use betterlite_core::api::interactions::utils::selection::InteractionsProvider;
use betterlite_http::interactions::base::{Logging, UpstreamResponse};
use betterlite_http::interactions::streaming::{AsyncStreamingConfig, SyncStreamingConfig};
use betterlite_http::proxy::StreamResponse;
use betterlite_interactions::types::response::InteractionsStreamChunk;
use betterlite_models::api_base_lookup::ApiBaseContext;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogSnapshot;

use crate::model_urls::base_url::VertexApiBaseHooks;
use crate::studio_interactions::decode;

use super::GoogleInteractionsConfig;
use super::convert::via_serde;
use super::error::GoogleInteractionError;
use super::params::decision_json;

impl ChunkTransform for GoogleInteractionsConfig {
    type Error = GoogleInteractionError;

    fn transform_streaming_response(
        &self,
        _model: Option<&str>,
        parsed_chunk: &JsonValue,
        _logging: &mut InteractionsLogging,
    ) -> Result<InteractionsStreamChunk, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                let document = decision_json(parsed_chunk);
                let record = decode::transform_streaming_response(&document)?;
                let converted: InteractionsStreamChunk =
                    via_serde(&record).map_err(GoogleInteractionError::Record)?;
                Ok(converted)
            }
        }
    }
}

struct StreamResources<'config> {
    hooks: VertexApiBaseHooks,
    resolution: ResolutionContext<'config>,
    model_alias_map: &'config BTreeMap<String, String>,
}

impl<'config> StreamResources<'config> {
    fn for_config(
        config: &'config GoogleInteractionsConfig,
        snapshot: &'config CatalogSnapshot,
    ) -> Self {
        Self {
            hooks: VertexApiBaseHooks,
            resolution: config.shared.tables.context(snapshot),
            model_alias_map: &config.shared.model_alias_map,
        }
    }

    const fn api_base(&self) -> SharedApiBase<'_> {
        SharedApiBase {
            context: ApiBaseContext {
                model_alias_map: self.model_alias_map,
                hooks: &self.hooks,
                resolution: &self.resolution,
            },
        }
    }
}

fn interactions_stream_setup<'setup>(
    config: &'setup GoogleInteractionsConfig,
    model: Option<&'setup str>,
    api_base: &'setup dyn InteractionsApiBase,
) -> InteractionsStreamSetup<'setup, GoogleInteractionsConfig, CallStreamLogging> {
    InteractionsStreamSetup {
        model,
        config: Arc::new(config.clone()),
        logging: CallStreamLogging::for_call(config.stream.clone()),
        litellm_metadata: None,
        custom_llm_provider: None,
        api_base,
    }
}

fn async_stream_iterator(
    config: &GoogleInteractionsConfig,
    response: StreamResponse,
    model: Option<&str>,
) -> Result<
    InteractionsStreamIterator<StreamResponse, GoogleInteractionsConfig, CallStreamLogging>,
    GoogleInteractionError,
> {
    let snapshot = config.shared.tables.model_cost.load();
    let resources = StreamResources::for_config(config, &snapshot);
    let api_base = resources.api_base();
    let setup = interactions_stream_setup(config, model, &api_base);
    InteractionsStreamIterator::new(response, setup).map_err(GoogleInteractionError::from)
}

impl AsyncStreamingConfig for GoogleInteractionsConfig {
    type AsyncStream = InteractionsStreamIterator<StreamResponse, Self, CallStreamLogging>;

    fn create_async_stream_iterator(
        &self,
        response: StreamResponse,
        model: Option<&str>,
        _logging: &mut Logging,
    ) -> Result<Self::AsyncStream, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                async_stream_iterator(self, response, model)
            }
        }
    }
}

impl SyncStreamingConfig for GoogleInteractionsConfig {
    type SyncStream =
        SyncInteractionsStreamIterator<InteractionBufferedResponse, Self, CallStreamLogging>;

    fn create_sync_stream_iterator(
        &self,
        response: UpstreamResponse,
        model: Option<&str>,
        _logging: &mut Logging,
    ) -> Result<Self::SyncStream, Self::Error> {
        match self.provider {
            InteractionsProvider::GoogleAiStudio | InteractionsProvider::VertexAi => {
                let buffered = InteractionBufferedResponse {
                    headers: response.headers.into_iter().collect(),
                    body: response.body,
                };
                let snapshot = self.shared.tables.model_cost.load();
                let resources = StreamResources::for_config(self, &snapshot);
                let api_base = resources.api_base();
                let setup = interactions_stream_setup(self, model, &api_base);
                SyncInteractionsStreamIterator::new(buffered, setup)
                    .map_err(GoogleInteractionError::from)
            }
        }
    }
}
