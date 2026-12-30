use betterlite_http::proxy::UpstreamResponse;
use betterlite_models::decisions::Json;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::compatible_wire::header_map;
use betterlite_openai::edenai_common::RESPONSE_COST_HEADER;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::openai_base_config::{Headers, Object};
use betterlite_openai::videos::create::VideoCreate;
use betterlite_openai::{
    edenai_image as image, edenai_speech as speech, edenai_transcription as audio,
    edenai_videos as videos,
};
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use http::HeaderMap;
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
#[serde(rename_all = "snake_case")]
enum Step {
    Form(IndexMap<String, Json>),
    Transcript {
        content_type: String,
        body: String,
    },
    Video(VideoCreate),
    Usage(String),
    Error(u16),
    Speech {
        voice: Option<SpeechVoice>,
        params: Object,
    },
    Cost(Headers),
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
        Step::Form(params) => Ok(json!(audio::form_fields("m", params))),
        Step::Transcript { content_type, body } => {
            let reply =
                audio::transform_response(body.as_bytes(), Some(content_type)).or_value_error()?;
            let headers = serde_json::to_value(reply.hidden_params.get("additional_headers"))?;
            Ok(json!({"text": reply.response.text, "cost": headers.get(RESPONSE_COST_HEADER)}))
        }
        Step::Video(params) => {
            let form = videos::create_request("m", "lake", "https://mock/v3/videos", params, None);
            Ok(
                json!({"data": form.fields, "files": form.files.len(), "multipart": videos::USE_MULTIPART_FORM_DATA}),
            )
        }
        Step::Usage(body) => {
            let raw = UpstreamResponse {
                status: 200,
                headers: HeaderMap::new(),
                body: body.as_bytes().to_vec(),
            };
            let created = videos::create_response("m", &raw.body, None).or_value_error()?;
            let status = videos::status_response(&raw, None).or_value_error()?;
            Ok(json!([created.usage, status.usage]))
        }
        Step::Error(status) => Ok(json!(error_statuses(*status))),
        Step::Speech { voice, params } => {
            let (mapped, options) = speech::map_openai_params(voice.as_ref(), params);
            let request = speech::transform_request("m", "hello", mapped.as_deref(), &options);
            Ok(
                json!({"supported": speech::SUPPORTED_PARAMS, "voice": mapped, "body": request.dict_body}),
            )
        }
        Step::Cost(headers) => speech_cost(headers),
        Step::Image { params, given } => {
            let mapped = image::map_openai_params(given, params);
            let body = image::request_body("m", "lake", &mapped);
            Ok(json!({"supported": image::SUPPORTED_PARAMS, "body": body}))
        }
    }
}

fn speech_cost(input: &Headers) -> HelperResult {
    let content = BinaryContent::from_response(UpstreamResponse {
        status: 200,
        headers: header_map(input).or_value_error()?,
        body: Vec::new(),
    });
    let reply = speech::transform_response(content);
    let cost = reply
        .response_cost
        .map(|amount| Number::from_str(&amount.normalize().to_string()))
        .transpose()?;
    Ok(json!(cost))
}

fn error_statuses(status: u16) -> [Option<u16>; 3] {
    let raw = UpstreamResponse {
        status,
        headers: HeaderMap::new(),
        body: b"bad".to_vec(),
    };
    let failures = [
        videos::status_response(&raw, None).err(),
        videos::content_response(&raw).err(),
        videos::list_response(&raw, None).err(),
    ];
    failures.map(|failure| {
        let Some(videos::EdenAiVideoError::EdenAi(error)) = failure else {
            return None;
        };
        Some(error.status_code)
    })
}
