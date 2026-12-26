use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::container_file_endpoints::call::ContainerFileCall;
use betterlite_core::api::container_resource_ops::ContainerOperationRequest;
use betterlite_core::api::container_router_calls::types::ContainerSdkError;
use betterlite_core::api::request_form::values::FormValue;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_openai::containers::container_file_http::ContainerFileUpload;
use betterlite_openai::openai_base_config::Object;
use betterlite_prompts::media_metadata::{FileBody, FileData};

use crate::api::container_file_requests::{ContainerFormValue, ContainerRequestData};
use crate::pre_call::failure::PreCallFailure;

pub(super) fn invalid(field: &str) -> PreCallFailure {
    PreCallFailure::Http {
        status: 400,
        detail: JsonValue::String(format!("invalid container request field: {field}")),
    }
}

pub(super) fn fields(data: &ContainerRequestData) -> Result<Object, PreCallFailure> {
    match data {
        ContainerRequestData::Json(body) => transcode(body).map_err(|_error| invalid("body")),
        ContainerRequestData::Form(form) => {
            let mut fields = Object::new();
            for (name, value) in form {
                match value {
                    ContainerFormValue::Single(_) if name == "file" => continue,
                    ContainerFormValue::Field(field) => {
                        fields.insert(
                            name.clone(),
                            field_value(field).ok_or_else(|| invalid(name))?,
                        );
                    }
                    ContainerFormValue::Single(_) | ContainerFormValue::Tuples(_) => {
                        return Err(invalid(name));
                    }
                }
            }
            Ok(fields)
        }
    }
}

fn field_value(value: &FormValue) -> Option<JsonValue> {
    match value {
        FormValue::Text(text) => Some(JsonValue::String(text.clone())),
        FormValue::Number(number) => Some(JsonValue::Number(number.clone())),
        FormValue::Other(json) => serde_json::to_value(json).ok(),
        FormValue::List(values) => values
            .iter()
            .map(field_value)
            .collect::<Option<Vec<_>>>()
            .map(JsonValue::Array),
        FormValue::Upload(_) | FormValue::NonFinite(_) => None,
    }
}

pub(super) fn upload(data: &ContainerRequestData) -> Option<ContainerFileUpload> {
    let ContainerRequestData::Form(form) = data else {
        return None;
    };
    let ContainerFormValue::Single(file) = form.get("file")? else {
        return None;
    };
    let file_data = FileData::Tuple3 {
        filename: Some(file.filename.clone()),
        content: FileBody::Bytes(file.content.clone()),
        content_type: file.content_type.clone(),
    };
    Some(ContainerFileUpload { file_data })
}

pub(super) fn resource_request(
    call: &ContainerFileCall,
) -> Result<ContainerOperationRequest<'_>, ContainerSdkError> {
    let container_id = call
        .container_id
        .as_deref()
        .ok_or_else(|| ContainerSdkError::Argument {
            key: "container_id".to_owned(),
            expected: "a string",
        })?;
    Ok(ContainerOperationRequest {
        container_id,
        timeout: call.timeout,
        api_key: call.api_key.clone(),
        api_base: call.api_base.as_deref(),
        api_version: call.api_version.as_deref(),
        custom_llm_provider: Some(&call.custom_llm_provider),
        extra_headers: call.extra_headers.as_ref(),
        extra_query: call.extra_query.as_ref(),
        extra_body: None,
        litellm_call_id: call.litellm_call_id.as_deref(),
        litellm_metadata: None,
        mock_response: call.mock_response.as_ref(),
        extras: Some(&call.extra),
    })
}
