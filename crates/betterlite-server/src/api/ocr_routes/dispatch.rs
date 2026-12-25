use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::LiteLlmParams;
use betterlite_ocr::json::{Json, Object as Options};
use betterlite_ocr::ocr_config::decode::to_json;
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_input::wire::decode_document;
use betterlite_ocr::ocr_input::{LiteLLMOcrRequest, OcrConnectionInputs, OcrDocumentInput};
use betterlite_ocr::ocr_provider::OcrConfigKind;
use betterlite_ocr::ocr_route::aocr;
use betterlite_ocr::request_format::OCR_REQUEST_FORMAT_PARAM;
use betterlite_ocr::response::OCRResponse;
use betterlite_openai::openai_base_config::Object;

use super::failure::RouteError;
use crate::api::ocr_wiring::client;
use crate::state::ServerState;

pub(super) async fn execute(
    server: &Arc<ServerState>,
    mut data: Object,
    upload: Option<OcrDocumentInput>,
) -> Result<OCRResponse, RouteError> {
    let document = match upload {
        Some(file) => file,
        None => {
            let inline = data
                .remove("document")
                .ok_or(OcrError::MissingField("document"))?;
            OcrDocumentInput::Document(decode_document(&to_json(&inline)?)?)
        }
    };
    let (request, slot) = sdk_request(server, &data, document)?;
    let ports = client(server, slot, request.config).await?;
    Ok(Box::pin(aocr(ports, request)).await?)
}

fn sdk_request(
    server: &ServerState,
    data: &Object,
    document: OcrDocumentInput,
) -> Result<(LiteLLMOcrRequest, Option<usize>), OcrError> {
    let name = data
        .get("model")
        .and_then(JsonValue::as_str)
        .ok_or(OcrError::MissingField("model"))?;
    let deployment = server
        .config
        .model_list
        .iter()
        .enumerate()
        .find(|(_, row)| row.model_name == name);
    let params = deployment.map(|(_, row)| &row.litellm_params);
    let model = params.and_then(|row| row.model.as_deref()).unwrap_or(name);
    let connection = connection_inputs(params, data)?;
    let mut request =
        LiteLLMOcrRequest::from_inputs(model, document, None, Options::new(), connection)?;
    let slot = deployment.map(|(index, _)| index);
    let aws = &server.config.sections.bedrock_settings.deployments;
    let region = slot
        .and_then(|index| aws.get(index))
        .and_then(|row| row.region_name.as_deref());
    options(&mut request, data, region)?;
    Ok((request, slot))
}

pub(super) fn options(
    request: &mut LiteLLMOcrRequest,
    data: &Object,
    region: Option<&str>,
) -> Result<(), OcrError> {
    let supported = request.config.get_supported_ocr_params(&request.model);
    let mut fields = supported.to_vec();
    fields.push(OCR_REQUEST_FORMAT_PARAM);
    if matches!(request.config, OcrConfigKind::VertexDeepSeek) {
        fields.extend(["stream", "temperature", "max_tokens", "top_p", "n", "stop"]);
    }
    for field in fields {
        if let Some(value) = data.get(field) {
            request
                .optional_params
                .insert(field.to_owned(), to_json(value)?);
        }
    }
    if matches!(
        request.config,
        OcrConfigKind::AwsTextract | OcrConfigKind::AwsTextractAnalyze
    ) && let Some(value) = region
    {
        request
            .optional_params
            .insert("aws_region_name".to_owned(), Json::Text(value.to_owned()));
    }
    Ok(())
}

fn connection_inputs(
    params: Option<&LiteLlmParams>,
    data: &Object,
) -> Result<OcrConnectionInputs, OcrError> {
    let timeout = data
        .get("timeout")
        .and_then(JsonValue::as_f64)
        .or_else(|| params.and_then(|row| row.timeout));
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
    connection.timeout = duration;
    Ok(connection)
}
