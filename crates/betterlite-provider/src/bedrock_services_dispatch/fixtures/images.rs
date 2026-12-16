use super::super::{PrepareError, ResponsesCall};
use super::{DispatchError, Fixture, Images, Operation, Output, Probe, dispatch};
use crate::{
    bedrock_interactive_dispatch::responses, bedrock_other_dispatch::test_support::source::Source,
};
use betterlite_bedrock::{
    model_routes::ParamMap, responses::request::FetchMode, signing::target::RegionInputs,
};
use betterlite_models::{
    params::ParameterError,
    resolution::{ResolutionContext, ResolutionRequest},
};
use betterlite_openai::{
    reasoning_models::DropParams,
    response_input::{ResponsesInput, ResponsesItem},
    response_params::bundled::BundledReasoningModels,
};
use betterlite_prompts::{
    arguments::json::Json, media::inline::RemoteMediaFetcher, media_fetch::error::ImageFetchError,
};
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use std::{
    collections::BTreeMap,
    future::ready,
    time::{Duration, UNIX_EPOCH},
};

const REQUEST_MODEL: &str = "bedrock/responses/openai.gpt-oss-120b";

pub(super) struct Call<'call> {
    pub url: &'call str,
    pub data: Option<&'call str>,
    pub batch: bool,
    pub api_base: Option<&'call str>,
    pub api_key: Option<&'call str>,
    pub leaf_api_base: Option<&'call str>,
    pub leaf_api_key: Option<&'call str>,
}

struct Auth<'call> {
    api_base: Option<&'call str>,
    api_key: Option<&'call SecretString>,
    leaf_api_base: Option<&'call str>,
    leaf_api_key: Option<&'call SecretString>,
}

struct Request<'call> {
    body: responses::BodyRequest<'call>,
    model_cost: &'call ParamMap,
    images: (Images, FetchMode),
    auth: Auth<'call>,
}

impl Images {
    fn lookup(&self, url: &str, batch: bool) -> Result<String, ImageFetchError> {
        self.mapped
            .get(url)
            .filter(|_| self.batch == batch)
            .cloned()
            .ok_or_else(|| ImageFetchError::Rejected {
                url: url.to_owned(),
            })
    }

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

impl RemoteMediaFetcher for Images {
    fn convert_url(
        &self,
        url: &str,
    ) -> impl Future<Output = Result<String, ImageFetchError>> + Send {
        ready(self.lookup(url, false))
    }
    fn convert_urls(
        &self,
        urls: &[String],
    ) -> impl Future<Output = Result<Vec<String>, ImageFetchError>> + Send {
        ready(urls.iter().map(|url| self.lookup(url, true)).collect())
    }
}

pub(super) async fn run(
    fixture: &Fixture,
    call: Call<'_>,
    resolution: &ResolutionContext<'_>,
) -> Result<Output, DispatchError> {
    let api_key = call.api_key.map(SecretString::from);
    let leaf_api_key = call.leaf_api_key.map(SecretString::from);
    let input = input(call.url);
    let params = decode(r#"{"background":true}"#)?;
    let model_cost =
        decode(r#"{"openai.gpt-oss-120b":{"supported_endpoints":["/v1/responses"]}}"#)?;
    let (fetcher, mode) = Images::mapped(call.url, call.data, call.batch);
    let body = responses::BodyRequest {
        input: &input,
        params: &params,
        model_info: None,
    };
    respond(
        fixture,
        resolution,
        Request {
            body,
            model_cost: &model_cost,
            images: (fetcher, mode),
            auth: Auth {
                api_base: call.api_base,
                api_key: api_key.as_ref(),
                leaf_api_base: call.leaf_api_base,
                leaf_api_key: leaf_api_key.as_ref(),
            },
        },
    )
    .await
}

fn decode<T>(input: &str) -> Result<T, DispatchError>
where
    T: DeserializeOwned,
{
    serde_json::from_str(input).map_err(|source| {
        DispatchError::Prepare(Box::new(PrepareError::Parameters(ParameterError::Encode {
            source,
        })))
    })
}

fn input(url: &str) -> ResponsesInput {
    let image = Json::Object(IndexMap::from([
        ("type".to_owned(), Json::Text("input_image".to_owned())),
        ("image_url".to_owned(), Json::Text(url.to_owned())),
        ("detail".to_owned(), Json::Text("auto".to_owned())),
    ]));
    let message = Json::Object(IndexMap::from([
        ("type".to_owned(), Json::Text("message".to_owned())),
        ("role".to_owned(), Json::Text("user".to_owned())),
        ("content".to_owned(), Json::List(vec![image])),
    ]));
    ResponsesInput::Items(vec![ResponsesItem(message)])
}

async fn respond<'call>(
    fixture: &'call Fixture,
    resolution: &'call ResolutionContext<'call>,
    request: Request<'call>,
) -> Result<Output, DispatchError> {
    let (fetcher, mode) = request.images;
    let aws = responses::AwsRequest {
        credentials: Probe::identity(),
        api_base: request.auth.leaf_api_base,
        aws_region_name: Some("us-east-1"),
        aws_bedrock_runtime_endpoint: None,
        environment_endpoint: None,
        region_inputs: RegionInputs::default(),
        api_key: request.auth.leaf_api_key,
        environment_token: None,
        headers: IndexMap::new(),
        signing_params: BTreeMap::new(),
        now: UNIX_EPOCH,
    };
    let mut capabilities = Probe;
    let call = ResponsesCall {
        request: ResolutionRequest {
            model: REQUEST_MODEL,
            custom_llm_provider: None,
            api_base: request.auth.api_base,
            api_key: request.auth.api_key,
        },
        context: resolution,
        aws,
        body: request.body,
        model_cost: request.model_cost,
        capabilities: &mut capabilities,
        drop_params: DropParams {
            global: false,
            request: false,
        },
        bundled: BundledReasoningModels::default(),
        deadline: Duration::from_secs(10),
        mode,
        transport: fixture,
    };
    let operation = Operation::<Probe, Probe>::Responses(Box::new(call));
    dispatch(operation, &Source::new(Probe::identity()), fixture, fetcher).await
}
