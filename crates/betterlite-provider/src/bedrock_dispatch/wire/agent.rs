use super::{pairs, signing};
use crate::bedrock_dispatch::runtime::call_values;
use crate::bedrock_dispatch::{gateway::rejected, transform::Inputs, urls};
use crate::operation::OperationError;
use crate::prepared::body::convert;
use betterlite_bedrock::{
    agentcore_request::{
        error::AgentCoreRequestError, payload::transform_request as agentcore_payload,
        signing as agentcore_signing, url::complete_url as agentcore_url,
    },
    aws_settings::sources::Credentials,
    credentials::error::CredentialError,
    invoke_agent::{
        error::InvokeAgentRequestError, payload, policy::SHOULD_FAKE_STREAM,
        signing as agent_signing,
    },
    model_routes::ParamMap,
    signing::{request::AwsSignedRequest, target::RegionInputs},
};
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::bedrock_config_selection::chat::BedrockChatConfigTag as Tag;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

struct AgentBody {
    url: String,
    headers: Vec<(String, Option<String>)>,
    options: ParamMap,
    data: IndexMap<String, Json>,
}

// InvokeAgent builds its URL from the call's AWS_BEDROCK_RUNTIME_ENDPOINT read, which the credentials stage may have answered
fn agent_body(
    inputs: &Inputs<'_>,
    region: RegionInputs<'_>,
    runtime_endpoint: Option<&str>,
) -> Result<AgentBody, OperationError> {
    let call = inputs.call;
    let mut headers = pairs(&call.headers);
    let mut options = call.optional.clone();
    let messages = &inputs.chat.request.messages;
    let (url, mut data) = if call.tag == Tag::AgentCore {
        if let Some(endpoint) = &call.api_base {
            let key = "aws_bedrock_runtime_endpoint".to_owned();
            options.insert(key, convert(endpoint)?);
        }
        let data = agentcore_payload(
            &convert::<_, Vec<_>>(messages)?,
            &options,
            &call.metadata,
            &mut headers,
            (inputs.runtime.sources.clock.next_id)(),
        )
        .map_err(rejected)?;
        let url = agentcore_url(&call.model, &options).map_err(rejected)?;
        (url, data)
    } else {
        let endpoint = urls::agent_endpoint(inputs, region, runtime_endpoint)?;
        let prompt = convert::<_, Vec<_>>(messages)?;
        let data = payload::transform_request(&prompt, &options).map_err(rejected)?;
        (endpoint, data)
    };
    // Both agent protocols apply HTTP overrides after transformation and before signing.
    if let Some(extra) = &call.extra_body {
        data.extend(convert::<_, IndexMap<String, Json>>(extra)?);
    }
    Ok(AgentBody {
        url,
        headers,
        options,
        data,
    })
}

pub(super) async fn sign<F, Fut>(
    inputs: &Inputs<'_>,
    settings: &AwsSettings,
    region_inputs: RegionInputs<'_>,
    resolve: F,
) -> Result<(AwsSignedRequest, bool), OperationError>
where
    F: FnOnce(&AwsSettings, &str) -> Fut,
    Fut: Future<Output = Result<Credentials, CredentialError>>,
{
    let values = call_values(inputs.runtime, settings, inputs.deployment);
    let body = agent_body(inputs, region_inputs, values.runtime_endpoint)?;
    if inputs.call.tag == Tag::AgentCore {
        let request = agentcore_signing::SignRequest {
            headers: &body.headers,
            optional_params: &body.options,
            request_data: &body.data,
            api_base: &body.url,
            model: Some(&inputs.call.model),
            api_key: inputs.call.api_key.as_ref(),
            configured_bearer: values.bearer,
            region_inputs,
            now: (inputs.runtime.sources.now)(),
        };
        return match agentcore_signing::sign_request(request, resolve).await {
            Ok(signed) => Ok((signed, false)),
            Err(AgentCoreRequestError::Signing { source }) => Err(signing(source)),
            Err(error) => Err(rejected(error)),
        };
    }
    let request = agent_signing::SignRequest {
        headers: &body.headers,
        optional_params: &body.options,
        request_data: &body.data,
        api_base: &body.url,
        model: Some(&inputs.call.model),
        api_key: inputs.call.api_key.as_ref(),
        configured_bearer: values.bearer,
        region_inputs,
        now: (inputs.runtime.sources.now)(),
        stream: Some(inputs.call.stream.0),
        fake_stream: Some(SHOULD_FAKE_STREAM),
    };
    match agent_signing::sign_request(request, resolve).await {
        Ok(signed) => Ok((signed, SHOULD_FAKE_STREAM)),
        Err(InvokeAgentRequestError::Signing { source }) => Err(signing(source)),
        Err(error) => Err(rejected(error)),
    }
}
