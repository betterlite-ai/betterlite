use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::LiteLlmParams;
use betterlite_ocr::json::{Json, Object as Options};
use betterlite_ocr::ocr_config::connection::OcrInputSource;
use betterlite_ocr::ocr_config::decode::to_json;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_input::arguments::consumed_optional_param_names;
use betterlite_ocr::ocr_input::wire::decode_document;
use betterlite_ocr::ocr_input::{LiteLLMOcrRequest, OcrConnectionInputs, OcrDocumentInput};
use betterlite_ocr::ocr_route::aocr;
use betterlite_ocr::response::OCRResponse;
use betterlite_openai::openai_base_config::Object;
use secrecy::SecretString;

use crate::api::ocr_wiring::client;
use crate::state::ServerState;

#[derive(Clone, Copy)]
pub(crate) enum Source {
    Config,
    Routed,
}

#[derive(thiserror::Error)]
#[error("{error}")]
pub(crate) struct Failed {
    #[source]
    pub(crate) error: OcrError,
    pub(crate) provider: Option<&'static str>,
}

impl fmt::Debug for Failed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Failed")
            .field("provider", &self.provider)
            .field("status", &self.error.http_status_code())
            .finish_non_exhaustive()
    }
}

pub(crate) async fn execute(
    server: &Arc<ServerState>,
    mut data: Object,
    upload: Option<OcrDocumentInput>,
    source: Source,
) -> Result<OCRResponse, Failed> {
    let unresolved = |error| Failed {
        error,
        provider: None,
    };
    let document = input_document(&mut data, upload).map_err(unresolved)?;
    let (request, slot) = sdk_request(server, &data, document, source).map_err(unresolved)?;
    let provider = Some(request.config.provider());
    let ports = match client(server, slot, request.config).await {
        Ok(ports) => ports,
        Err(error) => return Err(Failed { error, provider }),
    };
    Box::pin(aocr(ports, request))
        .await
        .map_err(|error| Failed { error, provider })
}

fn input_document(
    data: &mut Object,
    upload: Option<OcrDocumentInput>,
) -> Result<OcrDocumentInput, OcrError> {
    if let Some(file) = upload {
        return Ok(file);
    }
    let inline = data
        .remove("document")
        .ok_or(OcrError::MissingField("document"))?;
    let wire = to_json(&inline)?;
    Ok(OcrDocumentInput::Document(decode_document(&wire)?))
}

fn sdk_request(
    server: &ServerState,
    data: &Object,
    document: OcrDocumentInput,
    source: Source,
) -> Result<(LiteLLMOcrRequest, Option<usize>), OcrError> {
    let name = data
        .get("model")
        .and_then(JsonValue::as_str)
        .ok_or(OcrError::MissingField("model"))?;
    let deployment = match source {
        Source::Config => server
            .config
            .model_list
            .iter()
            .enumerate()
            .find(|(_, row)| row.model_name == name),
        Source::Routed => None,
    };
    let params = deployment.map(|(_, row)| &row.litellm_params);
    let model = params.and_then(|row| row.model.as_deref()).unwrap_or(name);
    let mut connection = connection_inputs(params, data)?;
    routed_connection(data, &mut connection);
    let slot = match source {
        Source::Config => deployment.map(|(index, _)| index),
        Source::Routed => routed_slot(server, data),
    };
    let aws = &server.config.sections.bedrock_settings.deployments;
    let region = slot
        .and_then(|index| aws.get(index))
        .and_then(|row| row.region_name.as_deref());
    let optional_params = options(model, data, region)?;
    let provider = data.get("custom_llm_provider").and_then(JsonValue::as_str);
    let request =
        LiteLLMOcrRequest::from_inputs(model, document, provider, optional_params, connection)?;
    Ok((request, slot))
}

fn routed_connection(data: &Object, connection: &mut OcrConnectionInputs) {
    if let Some(key) = data.get("api_key").and_then(JsonValue::as_str) {
        connection.api_key = Some(SecretString::from(key.to_owned()));
    }
    if let Some(base) = data.get("api_base").and_then(JsonValue::as_str) {
        connection.api_base = Some(base.to_owned());
    }
}

// Document preparation can fail before the provider has received a request.
macro_rules! document_errors {
    () => {
        OcrError::EmptyFile
            | OcrError::FileRead { .. }
            | OcrError::DocumentTask(_)
            | OcrError::InvalidMimeType(_)
            | OcrError::CohereImageOnly
            | OcrError::MissingDocumentUrl
            | OcrError::InvalidDataUri
            | OcrError::ReductoSource
            | OcrError::InlineDocumentTooLarge
            | OcrError::BlockedDocumentUrl
            | OcrError::DownloadDisabled
            | OcrError::DownloadTooLarge
            | OcrError::TooManyRedirects
    };
}

pub(crate) const fn provider_headers(error: &OcrError) -> Option<&[(String, String)]> {
    match error {
        OcrError::Provider { headers, .. } => Some(headers.as_slice()),
        document_errors!()
        | OcrError::RequestFormat
        | OcrError::RequestField { .. }
        | OcrError::MissingField(_)
        | OcrError::Pages(_)
        | OcrError::Features
        | OcrError::DotModel
        | OcrError::TooLarge { .. }
        | OcrError::ResponseField { .. }
        | OcrError::EmptyContent
        | OcrError::MissingRedirectLocation
        | OcrError::InvalidRedirect
        | OcrError::OperationStatus(_)
        | OcrError::NumericRange(_)
        | OcrError::PollLocation
        | OcrError::PollOrigin
        | OcrError::PollTimeout
        | OcrError::Unsupported(_)
        | OcrError::InvalidProvider(_)
        | OcrError::InvalidModel { .. }
        | OcrError::InvalidRequest(_)
        | OcrError::InvalidResponse(_)
        | OcrError::MissingAzureAiCredentials
        | OcrError::MissingDocIntelCredentials
        | OcrError::MissingReductoApiKey
        | OcrError::Secret(_)
        | OcrError::Auth(_)
        | OcrError::Transport(_)
        | OcrError::Params(_)
        | OcrError::Headers(_)
        | OcrError::Http(_) => None,
    }
}

fn routed_slot(server: &ServerState, data: &Object) -> Option<usize> {
    let id = data.get("model_info")?.get("id")?.as_str()?;
    server
        .executor
        .deployments
        .iter()
        .position(|row| row.model_id == id)
}

// Only the deployment and server environment can select credential sources.
const SERVER_AUTH_FIELDS: &[&str] = &[
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "aws_session_name",
    "aws_profile_name",
    "aws_role_name",
    "aws_web_identity_token",
    "aws_sts_endpoint",
    "aws_external_id",
    "azure_ad_token",
    "tenant_id",
    "client_id",
    "client_secret",
    "azure_scope",
    "azure_authority_host",
    "azure_credential",
    "azure_federated_token_file",
    "enable_azure_ad_token_refresh",
    "vertex_credentials",
    "vertex_ai_credentials",
    "vertex_project",
    "vertex_ai_project",
    "vertex_location",
    "vertex_ai_location",
];

pub(crate) fn options(
    model: &str,
    data: &Object,
    region: Option<&str>,
) -> Result<Options, OcrError> {
    let mut params = Options::new();
    let provider = data.get("custom_llm_provider").and_then(JsonValue::as_str);
    for field in consumed_optional_param_names(model, provider)? {
        let value = match field {
            "aws_region_name" => region.map(|name| Json::Text(name.to_owned())),
            name if SERVER_AUTH_FIELDS.contains(&name) => None,
            name => data.get(name).map(to_json).transpose()?,
        };
        if let Some(option) = value {
            params.insert(field.to_owned(), option);
        }
    }
    Ok(params)
}

pub(crate) fn connection_inputs(
    params: Option<&LiteLlmParams>,
    data: &Object,
) -> Result<OcrConnectionInputs, OcrError> {
    let timeout = data
        .get("timeout")
        .and_then(JsonValue::as_f64)
        .or_else(|| params?.timeout);
    let duration = timeout
        .map(Duration::try_from_secs_f64)
        .transpose()
        .map_err(|_source| OcrError::RequestField {
            path: "timeout".to_owned(),
        })?;
    let mut connection = OcrConnectionInputs::default();
    if let Some(row) = params {
        connection.api_key.clone_from(&row.api_key);
        connection.api_base.clone_from(&row.api_base);
    }
    if let Some(value) = data.get("extra_headers").filter(|item| !item.is_null()) {
        let Json::Object(headers) = to_json(value)? else {
            return Err(OcrError::RequestField {
                path: "extra_headers".to_owned(),
            });
        };
        connection.extra_headers = headers;
        connection
            .input_sources
            .insert("extra_headers".to_owned(), OcrInputSource::Request);
    }
    connection.timeout = duration;
    Ok(connection)
}
