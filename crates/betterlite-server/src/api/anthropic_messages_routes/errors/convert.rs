use std::collections::BTreeMap;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::CALL_ID_HEADER;
use super::FailureKind;
use crate::api::anthropic_messages_routes::hooks::FailureException;
use crate::api::anthropic_messages_routes::state::MessagesSettings;
use crate::custom_headers::custom_headers;
use crate::custom_headers::input::{CustomHeadersInput, KeyHeaderView};
use crate::sse_error_frames::exception_detail_parts;

// with_litellm_call_id: the header the exception carries, or the call id when the header is absent
#[must_use]
fn with_litellm_call_id(mut exception: ProxyException, call_id: Option<&str>) -> ProxyException {
    if let Some(identifier) = call_id {
        exception
            .headers
            .entry(CALL_ID_HEADER.to_owned())
            .or_insert_with(|| identifier.to_owned());
    }
    exception
}

// proxy_exception_from_http_exception: detail parts, its status and the ordinary-failure headers
fn http_exception(
    status: u16,
    detail: &JsonValue,
    headers: BTreeMap<String, String>,
) -> ProxyException {
    let (message, structured) = exception_detail_parts(detail);
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: openai_error_type(None, status).to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers,
        openai_code: None,
        provider_specific_fields: structured.unwrap_or_default(),
    })
}

// The headers LiteLLM builds before it looks at the exception class: cost 0, the data's model id, the version
fn failure_headers(
    key: KeyHeaderView,
    call_id: Option<&str>,
    data: &JsonMap,
    timeout: Option<f64>,
    settings: &MessagesSettings,
) -> BTreeMap<String, String> {
    let model_id = request_model_id(data).map_or_else(String::new, str::to_owned);
    let model_region = key.allowed_model_region.clone();
    let input = CustomHeadersInput {
        key,
        call_id: call_id.map(str::to_owned),
        model_id: Some(model_id),
        cache_key: None,
        api_base: None,
        version: Some(settings.version.clone()),
        model_region,
        response_cost: Some(JsonValue::from(0_i64)),
        hidden_params: JsonMap::new(),
        fastest_batch: None,
        request_data: data.clone(),
        timeout,
        logging: None,
        read_timing_from_logging: true,
        extra: Vec::new(),
    };
    custom_headers(&input, settings.detailed_timing)
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name?;
            value
                .to_str()
                .ok()
                .map(|text| (name.as_str().to_owned(), text.to_owned()))
        })
        .collect()
}

fn request_model_id(data: &JsonMap) -> Option<&str> {
    data.get("litellm_metadata")?
        .get("model_info")?
        .get("id")?
        .as_str()
}

// error_status_code's status map, then openai_error_type's fallbacks
fn openai_error_type(carried: Option<&str>, status: u16) -> &str {
    if let Some(error_type) = carried.filter(|text| *text != "None") {
        return error_type;
    }
    match status {
        401 => "authentication_error",
        403 => "permission_error",
        429 => "rate_limit_error",
        below_five_hundred if below_five_hundred < 500 => "invalid_request_error",
        _ => "internal_server_error",
    }
}

// The exception LiteLLM answers with, and the class name its error facts name
pub(crate) fn converted(
    kind: FailureKind,
    key: KeyHeaderView,
    call_id: Option<&str>,
    data: &JsonMap,
    settings: &MessagesSettings,
) -> Option<(ProxyException, &'static str)> {
    match kind {
        FailureKind::Proxy(exception) => {
            Some((with_litellm_call_id(*exception, call_id), "ProxyException"))
        }
        FailureKind::Http { status, detail } => {
            let headers = failure_headers(key, call_id, data, None, settings);
            Some((http_exception(status, &detail, headers), "HTTPException"))
        }
        FailureKind::Ordinary(ordinary) => {
            let fields = *ordinary;
            let headers = failure_headers(key, call_id, data, fields.timeout, settings);
            let exception = ProxyException::new(ProxyExceptionInit {
                message: fields.message,
                error_type: openai_error_type(fields.error_type.as_deref(), fields.status)
                    .to_owned(),
                param: fields.param.filter(|text| text != "None"),
                code: ExceptionCode::Status(i64::from(fields.status)),
                headers,
                openai_code: None,
                provider_specific_fields: BTreeMap::new(),
            });
            Some((with_litellm_call_id(exception, call_id), "Exception"))
        }
        FailureKind::Context(_) | FailureKind::Blocked(_) => None,
    }
}

pub(crate) fn failure_exception<'failure>(
    kind: &'failure FailureKind,
) -> FailureException<'failure> {
    match kind {
        FailureKind::Proxy(exception) => FailureException::Proxy(exception.as_ref()),
        FailureKind::Http { status, detail } => FailureException::Http {
            status: *status,
            detail,
        },
        FailureKind::Context(context) => FailureException::Other {
            message: &context.message,
        },
        FailureKind::Blocked(failure) => FailureException::ModifyResponse(failure),
        FailureKind::Ordinary(ordinary) => FailureException::Other {
            message: ordinary.message.as_str(),
        },
    }
}

// str(e) for the log line, and the exact 499 detail log_llm_api_exception treats as a disconnect
pub(crate) fn failure_text(kind: &FailureKind) -> (String, bool) {
    match kind {
        FailureKind::Proxy(exception) => (exception.message.clone(), false),
        FailureKind::Http { status, detail } => {
            let disconnected = *status == 499
                && matches!(detail, JsonValue::String(text) if text == "Client disconnected the request");
            (format!("{status}: {detail}"), disconnected)
        }
        FailureKind::Context(context) => (context.message.clone(), false),
        FailureKind::Blocked(failure) => (failure.message.clone(), false),
        FailureKind::Ordinary(ordinary) => (ordinary.message.clone(), false),
    }
}
