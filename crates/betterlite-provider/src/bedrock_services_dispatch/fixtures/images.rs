use super::{DispatchError, Fixture, Images, Operation, Output, Probe, dispatch};
use crate::{
    bedrock_interactive_dispatch::responses, bedrock_other_dispatch::test_support::source::Source,
};
use betterlite_bedrock::{
    model_routes::ParamMap, responses::request::FetchMode, signing::target::RegionInputs,
};
use betterlite_openai::{
    reasoning_models::DropParams, response_input::ResponsesInput,
    response_params::bundled::BundledReasoningModels,
};
use indexmap::IndexMap;
use serde_json::json;
use std::{
    collections::BTreeMap,
    time::{Duration, UNIX_EPOCH},
};
const RESPONSES: &str = "openai.gpt-oss-120b";

impl Images {
    fn mapped(url: &str, data: Option<&str>, batch: bool) -> (Self, FetchMode) {
        let fetcher = Self {
            mapped: data
                .map(|value| (url.to_owned(), value.to_owned()))
                .into_iter()
                .collect(),
            batch,
        };
        let mode = if batch {
            FetchMode::Batch
        } else {
            FetchMode::Each
        };

        (fetcher, mode)
    }
}
impl Fixture {
    pub(super) async fn images(
        &self,
        url: &str,
        data: Option<&str>,
        batch: bool,
    ) -> Result<Output, DispatchError> {
        let input: ResponsesInput = serde_json::from_value(
            json!([{"type":"message","role":"user","content":[{"type":"input_image","image_url":url,"detail":"auto"}]}]),
        )?;
        let params = serde_json::from_str(r#"{"background":true}"#)?;
        let model_cost = serde_json::from_str(
            r#"{"openai.gpt-oss-120b":{"supported_endpoints":["/v1/responses"]}}"#,
        )?;
        let (fetcher, mode) = Images::mapped(url, data, batch);
        let body = responses::BodyRequest {
            input: &input,
            params: &params,
            model_info: None,
        };
        self.respond(body, &model_cost, fetcher, mode).await
    }

    async fn respond(
        &self,
        body: responses::BodyRequest<'_>,
        model_cost: &ParamMap,
        fetcher: Images,
        mode: FetchMode,
    ) -> Result<Output, DispatchError> {
        let aws = responses::AwsRequest {
            credentials: Probe::identity(),
            api_base: None,
            aws_region_name: Some("us-east-1"),
            aws_bedrock_runtime_endpoint: None,
            environment_endpoint: None,
            region_inputs: RegionInputs::default(),
            api_key: None,
            environment_token: None,
            headers: IndexMap::new(),
            signing_params: BTreeMap::new(),
            now: UNIX_EPOCH,
        };
        let mut capabilities = Probe;
        let call = responses::Operation {
            aws,
            body,
            model: Some(RESPONSES),
            model_cost,
            fetcher: (),
            capabilities: &mut capabilities,
            drop_params: DropParams {
                global: false,
                request: false,
            },
            bundled: BundledReasoningModels::default(),
            deadline: Duration::from_secs(10),
        };
        let operation = Operation::<Probe, Probe>::Responses(Box::new(call), mode, self);
        dispatch(operation, &Source::new(Probe::identity()), self, fetcher).await
    }
}
