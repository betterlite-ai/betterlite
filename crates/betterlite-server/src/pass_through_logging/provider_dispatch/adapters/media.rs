use std::sync::Arc;

use async_trait::async_trait;
use betterlite_models::decisions::Json;

use super::super::branch::{ProviderBranch, branch_name};
use super::super::error::ProviderLogError;
use super::super::handler::{ProviderLogHandler, ProviderLogOutcome};
use super::super::input::ProviderLogInput;
use super::super::shaping::body;
use super::Leaves;
use super::leaves::{DeepgramArguments, FalArguments};

// B3643 builds the Vertex Live handler; until then the branch is wired and reports itself as not built.
pub(crate) struct VertexAiLiveAdapter;

#[async_trait]
impl ProviderLogHandler for VertexAiLiveAdapter {
    async fn handle(
        &self,
        _input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        Err(ProviderLogError::NotBuilt {
            branch: branch_name(ProviderBranch::VertexAiLive),
        })
    }
}

// Deepgram's handler takes the object members of a list body and the upstream request URL as text.
pub(crate) struct DeepgramAdapter {
    leaves: Arc<dyn Leaves>,
}

impl DeepgramAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for DeepgramAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            request_url,
            response_body,
            kwargs,
            ..
        } = input;
        let messages = body::list_members(response_body.as_ref())
            .map_err(|source| ProviderLogError::handler(ProviderBranch::DeepgramListen, source))?;
        self.leaves
            .deepgram_listen(DeepgramArguments {
                logging_obj,
                upstream_url: request_url.as_str(),
                messages: &messages,
                kwargs: &kwargs,
            })
            .await
    }
}

// Fal's handler takes the object body, the request body and the kwargs as one map.
pub(crate) struct FalAiAdapter {
    leaves: Arc<dyn Leaves>,
}

impl FalAiAdapter {
    #[must_use]
    pub(crate) fn new(leaves: Arc<dyn Leaves>) -> Self {
        Self { leaves }
    }
}

#[async_trait]
impl ProviderLogHandler for FalAiAdapter {
    async fn handle(
        &self,
        input: ProviderLogInput<'_>,
    ) -> Result<ProviderLogOutcome, ProviderLogError> {
        let ProviderLogInput {
            logging_obj,
            request_body,
            url_route,
            response_body,
            kwargs,
            ..
        } = input;
        let parsed_body = Json::Object(
            body::object_body(response_body.as_ref())
                .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))?,
        );
        let request = body::object_from_map(request_body)
            .map_err(|source| ProviderLogError::handler(ProviderBranch::FalAi, source))?;
        self.leaves.fal_ai(FalArguments {
            logging_obj,
            url_route,
            response_body: &parsed_body,
            request_body: &request,
            kwargs: &kwargs,
        })
    }
}
