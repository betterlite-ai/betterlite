use betterlite_models::decisions::Json;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::branch::{
    ProviderBranch, branch_name, select_provider_branch,
};
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::input::PassThroughResponseBody;
use betterlite_server_passthrough::pass_through_logging::provider_dispatch::shaping::body::{
    list_members, object_body, object_from_map, optional_object_body,
};
use serde::{Deserialize, Serialize};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    url_route: String,
    #[serde(default)]
    custom_llm_provider: Option<String>,
    #[serde(default)]
    response_body: Option<PassThroughResponseBody>,
}

#[derive(Serialize)]
struct Answer {
    branch: Option<&'static str>,
    response_body: Json,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let selected =
            select_provider_branch(&input.url_route, input.custom_llm_provider.as_deref());
        let response_body = match selected {
            Some(branch) => response_body_for(branch, input.response_body.as_ref())?,
            None => Json::Null,
        };
        let answer = Answer {
            branch: selected.map(branch_name),
            response_body,
        };
        serde_json::to_value(answer).or_value_error()
    }
}

// The response_body argument LiteLLM hands the handler that owns the branch, or None for the ones it sends none.
fn response_body_for(
    branch: ProviderBranch,
    response_body: Option<&PassThroughResponseBody>,
) -> Result<Json, serde_json::Error> {
    match branch {
        ProviderBranch::Gemini
        | ProviderBranch::Anthropic
        | ProviderBranch::Cohere
        | ProviderBranch::OpenAi
        | ProviderBranch::Cursor
        | ProviderBranch::Typesafe
        | ProviderBranch::FalAi => Ok(Json::Object(object_body(response_body)?)),
        ProviderBranch::Tinyfish => optional_object_body(response_body)?
            .map_or_else(|| Ok(Json::Null), |object| Ok(Json::Object(object))),
        ProviderBranch::AzureSpeech => raw_body(response_body),
        ProviderBranch::VertexAiLive | ProviderBranch::DeepgramListen => {
            Ok(Json::List(list_members(response_body)?))
        }
        ProviderBranch::Vertex | ProviderBranch::ComprehendMedical | ProviderBranch::Transcribe => {
            Ok(Json::Null)
        }
    }
}

// LiteLLM's Azure Speech argument: the raw response body, whatever shape it has.
fn raw_body(response_body: Option<&PassThroughResponseBody>) -> Result<Json, serde_json::Error> {
    match response_body {
        Some(PassThroughResponseBody::Object(map)) => Ok(Json::Object(object_from_map(map)?)),
        Some(PassThroughResponseBody::List(_)) => Ok(Json::List(list_members(response_body)?)),
        None => Ok(Json::Null),
    }
}
