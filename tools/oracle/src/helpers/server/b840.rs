use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_router::classifier_verdict::rubric::ClassificationRubric;
use betterlite_server_management::model_prompt_preview::preview::{
    DefaultPromptQuery, PreviewError, default_prompt, preview,
};
use betterlite_server_management::model_prompt_preview::request::{
    DEFAULT_CONTEXT_WINDOW_SIZE, PreviewRequest,
};
use serde::Deserialize;
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde_json::{Value, json};

#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    transport: String,
    #[serde(default)]
    context_window_size: Option<i64>,
    #[serde(default)]
    tier_labels: Option<String>,
    #[serde(default)]
    classification_rubric: Option<String>,
    #[serde(default)]
    body: Option<Value>,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let outcome = match input.transport.as_str() {
            "get" => default_prompt(&query(input)?),
            "post" => match posted_request(input) {
                Ok(request) => preview(&request),
                Err(binding_failure) => return Ok(binding_failure),
            },
            other => return Err(input_error(format!("unknown transport {other}"))),
        };
        match outcome {
            Ok(prompt) => Ok(json!({"prompt": prompt, "failure": null})),
            Err(error) => Ok(failure_value(&error)),
        }
    }
}

// the GET transport: bind the query the route binds, then run the endpoint body
fn query(input: &Input) -> Result<DefaultPromptQuery<'_>, Box<HelperError>> {
    let rubric = match input.classification_rubric.as_deref() {
        Some(text) => {
            let Ok(rubric) =
                ClassificationRubric::deserialize(StrDeserializer::<ValueError>::new(text))
            else {
                return Err(input_error(format!("unknown classification_rubric {text}")));
            };
            Some(rubric)
        }
        None => None,
    };
    Ok(DefaultPromptQuery {
        context_window_size: input
            .context_window_size
            .unwrap_or(DEFAULT_CONTEXT_WINDOW_SIZE),
        tier_labels: input.tier_labels.as_deref(),
        classification_rubric: rubric,
    })
}

// FastAPI answers a body the request model cannot bind with 422, before the endpoint body runs
fn posted_request(input: &Input) -> Result<PreviewRequest, Value> {
    let body = input.body.clone().unwrap_or(Value::Null);
    match serde_json::from_value(body) {
        Ok(request) => Ok(request),
        Err(_) => Err(json!({
            "prompt": null,
            "failure": {"type": "validation_error", "param": null, "code": "422"},
        })),
    }
}

fn failure_value(error: &PreviewError) -> Value {
    let failure = error.response();
    json!({
        "prompt": null,
        "failure": {
            "type": failure.error_type.to_string(),
            "param": failure.param,
            "code": failure.code,
        },
    })
}

fn input_error(message: String) -> Box<HelperError> {
    Box::new(HelperError {
        class: "InvalidInput".to_owned(),
        status: None,
        error_type: None,
        param: None,
        code: None,
        message,
    })
}
