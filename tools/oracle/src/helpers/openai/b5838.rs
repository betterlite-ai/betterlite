use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::videos::create::VideoCreate;
use betterlite_openai::{
    edenai_image as image, edenai_speech as speech, edenai_transcription as audio,
    edenai_videos as videos,
};
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use http::{HeaderMap, HeaderName, HeaderValue};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Number, json};
use std::str::FromStr as _;

pub(crate) struct Op;

#[derive(Deserialize)]
pub(crate) struct Case {
    steps: Vec<Step>,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Step {
    Form {
        params: IndexMap<String, Json>,
    },
    Transcript {
        content_type: String,
        body: String,
    },
    Video {
        params: VideoCreate,
    },
    Usage {
        body: String,
    },
    Error {
        status: u16,
    },
    Speech {
        voice: Option<SpeechVoice>,
        params: Object,
    },
    Cost {
        headers: Headers,
    },
    Image {
        params: Object,
        given: Object,
    },
}

impl Helper for Op {
    type Input = Case;

    fn run(input: &Case) -> HelperResult {
        let steps = input
            .steps
            .iter()
            .map(step)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(json!({"steps": steps}))
    }
}

fn step(input: &Step) -> HelperResult {
    match input {
        Step::Form { params } => Ok(json!(audio::form_fields("m", params))),
        Step::Transcript { content_type, body } => {
            let reply =
                audio::transform_response(body.as_bytes(), Some(content_type)).or_value_error()?;
            let headers = serde_json::to_value(reply.hidden_params.get("additional_headers"))?;
            Ok(json!({"text": reply.response.text, "cost": headers.get(RESPONSE_COST_HEADER)}))
        }
        Step::Video { params } => {
            let form = videos::create_request("m", "lake", "https://mock/v3/videos", params, None);
            Ok(
                json!({"data": form.fields, "files": form.files.len(), "multipart": videos::USE_MULTIPART_FORM_DATA}),
            )
        }
        Step::Usage { body } => {
            let raw = body.as_bytes();
            let created = videos::create_response("m", raw, None).or_value_error()?;
            let status =
                videos::status_response(200, raw, None, &Headers::new()).or_value_error()?;
            Ok(json!([created.usage, status.usage]))
        }
        Step::Error { status } => {
            let headers = Headers::new();
            let failures = [
                videos::status_response(*status, b"bad", None, &headers).err(),
                videos::content_response(*status, b"bad", &headers).err(),
                videos::list_response(*status, b"bad", None, &headers).err(),
            ];
            let codes = failures.map(|failure| {
                let Some(videos::EdenAiVideoError::EdenAi(error)) = failure else {
                    return None;
                };
                Some(error.status_code)
            });
            Ok(json!(codes))
        }
        Step::Speech { voice, params } => {
            let (mapped, options) = speech::map_openai_params(voice.as_ref(), params);
            let request = speech::transform_request("m", "hello", mapped.as_deref(), &options);
            Ok(
                json!({"supported": speech::SUPPORTED_PARAMS, "voice": mapped, "body": request.dict_body}),
            )
        }
        Step::Cost { headers } => speech_cost(headers),
        Step::Image { params, given } => {
            let mapped = image::map_openai_params(given, params);
            let body = image::request_body("m", "lake", &mapped);
            Ok(json!({"supported": image::SUPPORTED_PARAMS, "body": body}))
        }
    }
}

fn speech_cost(input: &Headers) -> HelperResult {
    let mut headers = HeaderMap::new();
    for (name, value) in input {
        let key = HeaderName::from_bytes(name.as_bytes()).or_value_error()?;
        headers.insert(key, HeaderValue::from_str(value).or_value_error()?);
    }
    let reply = speech::transform_response(UpstreamResponse {
        status: 200,
        headers,
        body: Vec::new(),
    });
    let cost = reply
        .response_cost
        .map(|amount| Number::from_str(&amount.normalize().to_string()))
        .transpose()?;
    Ok(json!(cost))
}
