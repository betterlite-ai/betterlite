use betterlite_openai::openai_base_config::Object;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::HelperResult;
use betterlite_provider::api::speech_http::{SpeechCall, SpeechParams};
use betterlite_provider::api::speech_provider_contract::{SpeechHeaders, SpeechRequestInput};
use betterlite_provider::gateway_provider_dispatch::context::EdenLookup;
use betterlite_provider::gateway_provider_dispatch::speech::{Prepared, prepare};
use secrecy::SecretString;
use serde_json::json;

use super::fixtures::inputs;
use super::input::{Case, Provider};
use super::input_failure;

pub(super) fn run(case: &Case) -> HelperResult {
    if case.provider != Provider::Edenai {
        return Err(input_failure(format!(
            "{} has no speech arm",
            case.provider.slug()
        )));
    }
    let (runtime, secrets, settings) = inputs(case)?;
    let params = SpeechParams {
        api_key: case.api_key.clone().map(SecretString::from),
        api_base: case.api_base.clone(),
        ssl_verify: None,
    };
    let env = runtime
        .block_on(EdenLookup::Authenticated.environment(
            &secrets,
            params.api_key.as_ref(),
            settings.api_key.as_ref(),
            params.api_base.as_deref(),
        ))
        .or_value_error()?;
    let optional = options(case);
    let call = SpeechCall {
        model: &case.model,
        input: case
            .input
            .as_deref()
            .ok_or_else(|| input_failure(String::from("the speech case names no input")))?,
        voice: None,
        optional_params: &optional,
        litellm_params: &Object::new(),
        extra_headers: None,
        params: &params,
        timeout: None,
    };
    let prepared = prepare(call, case.voice.as_ref(), None, &env).or_value_error()?;
    view(&prepared)
}

fn view(prepared: &Prepared<'_>) -> HelperResult {
    let config = prepared.config();
    let request = &prepared.call;
    let params = request.params;
    let headers = config.validate_environment(
        &SpeechHeaders::new(),
        request.model,
        params.api_key.as_ref(),
        params.api_base.as_deref(),
    );
    let url = config
        .complete_url(
            request.model,
            params.api_base.as_deref(),
            request.litellm_params,
        )
        .or_value_error()?;
    let body = config.speech_request(&SpeechRequestInput {
        model: request.model,
        input: request.input,
        voice: request.voice,
        optional_params: request.optional_params,
        litellm_params: request.litellm_params,
        headers: &headers,
    });
    Ok(json!({
        "request": {"url": url, "headers": {"authorization": headers.get("Authorization")}},
        "body": body.dict_body,
    }))
}

fn options(case: &Case) -> Object {
    let mut optional = Object::new();
    if let Some(format) = &case.response_format {
        optional.insert(String::from("response_format"), json!(format));
    }
    if let Some(speed) = case.speed {
        optional.insert(String::from("speed"), json!(speed));
    }
    optional
}
