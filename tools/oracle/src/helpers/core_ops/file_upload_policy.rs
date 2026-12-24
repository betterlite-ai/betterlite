use std::convert::Infallible;
use std::io::Cursor;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use betterlite_config::sections::file_upload_routing::{FILES_SETTINGS, get_files_provider_config};
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::file_batch_guardrails::record_json::RecordJson;
use betterlite_core::api::file_batch_guardrails::record_json::dumps::{Rendering, dumps};
use betterlite_core::api::file_batch_guardrails::record_json::text::RecordText;
use betterlite_core::api::file_upload_routing::error::UploadPolicyError;
use betterlite_core::api::file_upload_routing::first_record::{
    decode_file_first_record, first_stream_record, record_model,
};
use betterlite_core::api::file_upload_routing::passthrough::{
    DeploymentModels, PassthroughUpload, validate_passthrough_upload,
};
use betterlite_core::api::model_credentials::CredentialSource;
use betterlite_models::model_registration::JsonObject;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::fine_tuning_provider_config::{CaseInput, run_settings_steps};

#[derive(Debug, Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    Settings(CaseInput),
    Passthrough(PassthroughCall),
    FirstRecord(FirstRecordCall),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PassthroughCall {
    purpose: String,
    target_model_names: Vec<String>,
    model: Option<String>,
    target_storage: Option<String>,
    team_id: Option<String>,
    router: Option<Deployments>,
}

// the router as a case scripts it: credentials by model id and the model_info of each deployment a name reaches
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Deployments {
    credentials: IndexMap<String, JsonObject>,
    model_infos: IndexMap<String, Vec<JsonObject>>,
}

impl CredentialSource for Deployments {
    // the scripted router answers what the case says and cannot fail
    type Error = Infallible;

    fn credentials_with_provider(
        &self,
        model_id: &str,
        _team_id: Option<&str>,
    ) -> Result<Option<JsonObject>, Infallible> {
        Ok(self.credentials.get(model_id).cloned())
    }
}

impl DeploymentModels for Deployments {
    fn model_list(
        &self,
        model_name: &str,
        _team_id: Option<&str>,
    ) -> Result<Vec<JsonObject>, Infallible> {
        Ok(self
            .model_infos
            .get(model_name)
            .cloned()
            .unwrap_or_default())
    }
}

// base64 content, read as the bytes an upload holds or as its spooled stream
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FirstRecordCall {
    content: String,
    stream: bool,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        match input {
            Input::Settings(settings) => {
                run_settings_steps(settings, FILES_SETTINGS, get_files_provider_config)
            }
            Input::Passthrough(call) => passthrough(call),
            Input::FirstRecord(call) => first_record(call),
        }
    }
}

fn passthrough(call: &PassthroughCall) -> HelperResult {
    let upload = PassthroughUpload {
        purpose: &call.purpose,
        target_model_names: &call.target_model_names,
        model: call.model.as_deref(),
        target_storage: call.target_storage.as_deref(),
        team_id: call.team_id.as_deref(),
    };
    let exception = match validate_passthrough_upload(&upload, call.router.as_ref()) {
        Ok(()) => return Ok(Value::Null),
        Err(UploadPolicyError::Proxy(exception)) => exception,
        Err(UploadPolicyError::Source { source, .. }) => match source {},
        Err(UploadPolicyError::Unauthorized(never)) => match never {},
    };
    let status = exception.code.parse::<u16>().ok();
    Ok(json!({
        "message": exception.message,
        "type": exception.error_type,
        "param": exception.param,
        "code": exception.code,
        "status": status,
    }))
}

fn first_record(call: &FirstRecordCall) -> HelperResult {
    let bytes = BASE64.decode(&call.content).or_value_error()?;
    let record = if call.stream {
        first_stream_record(&mut Cursor::new(bytes))
    } else {
        decode_file_first_record(&bytes, &ApiLimits::default()).or_value_error()?
    };
    let model = match &record {
        Some(RecordJson::Object(members)) => record_model(members).cloned(),
        Some(
            RecordJson::Null
            | RecordJson::Bool(_)
            | RecordJson::Number(_)
            | RecordJson::Text(_)
            | RecordJson::List(_),
        )
        | None => None,
    };
    // the values as json.loads made them, through the record's own Python rendering
    let answer = RecordJson::Object(IndexMap::from([
        (
            RecordText::from("record"),
            record.unwrap_or(RecordJson::Null),
        ),
        (RecordText::from("model"), model.unwrap_or(RecordJson::Null)),
    ]));
    serde_json::from_str(&dumps(&answer, Rendering::AsRead)).or_value_error()
}
