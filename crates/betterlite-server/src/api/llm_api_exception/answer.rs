use std::collections::BTreeMap;
use std::panic::Location;
use std::str;

use betterlite_auth::known_proxy_routes::known_proxy_route;
use betterlite_config::sections::settings::JsonValue;
use betterlite_error::envelope::is_unsafe_header_name;
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_reporting::bug_report::notice::{bug_report_notice, strip_bug_report_notice};
use betterlite_reporting::safe_proxy_config::ProxyCall;

use super::{FailureCall, LlmApiAnswer, LlmApiFailure, PlainFailure, StatusAnswer};
use crate::api::proxy_endpoint_support::FailureFacts;
use crate::sse_error_frames::exception_detail_parts;

pub(super) fn answer(
    failure: LlmApiFailure,
    headers: BTreeMap<String, String>,
    call: &FailureCall<'_>,
    path: Option<&str>,
) -> LlmApiAnswer {
    match failure {
        LlmApiFailure::Proxy(mut exception) => {
            exception
                .headers
                .retain(|name, _| !is_unsafe_header_name(name));
            exception.headers.extend(headers);
            LlmApiAnswer::Proxy(exception)
        }
        // proxy_exception_from_http_exception: an HTTPException carries no type or param of its own
        LlmApiFailure::Http { status, detail, .. } => {
            let (message, fields) = exception_detail_parts(&detail);
            LlmApiAnswer::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
                message,
                error_type: openai_error_type_for(status).to_owned(),
                param: None,
                code: ExceptionCode::Status(i64::from(status)),
                headers,
                openai_code: None,
                provider_specific_fields: fields.unwrap_or_default(),
            })))
        }
        LlmApiFailure::Upstream { status, body, .. } => upstream_answer(status, &body, headers),
        LlmApiFailure::Other(plain) => other_answer(*plain, headers, call, path),
    }
}

// HTTPException(status_code=response.status_code, detail={"error": body.decode("utf-8")})
fn upstream_answer(status: u16, body: &[u8], headers: BTreeMap<String, String>) -> LlmApiAnswer {
    let Ok(text) = str::from_utf8(body) else {
        // LiteLLM's decode raises out of the handler, so the caller gets a 500 either way
        return LlmApiAnswer::Status(StatusAnswer {
            status: 500,
            detail: JsonValue::from("the provider's error body is not UTF-8"),
            headers,
        });
    };
    let mut detail = JsonMap::new();
    detail.insert("error".to_owned(), JsonValue::from(text));
    LlmApiAnswer::Status(StatusAnswer {
        status,
        detail: JsonValue::Object(detail),
        headers,
    })
}

fn other_answer(
    plain: PlainFailure,
    headers: BTreeMap<String, String>,
    call: &FailureCall<'_>,
    path: Option<&str>,
) -> LlmApiAnswer {
    let carried = |field: Option<String>| field.filter(|text| text != "None");
    if plain.attribute_error {
        return LlmApiAnswer::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
            message: format!("Invalid request format: {}", plain.message),
            error_type: "invalid_request_error".to_owned(),
            param: None,
            code: ExceptionCode::Status(400),
            headers,
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })));
    }
    let status = plain.status.filter(|status| (400..=599).contains(status));
    let code = status.unwrap_or(500);
    let error_type =
        carried(plain.error_type.clone()).unwrap_or_else(|| openai_error_type_for(code).to_owned());
    if status.is_none() {
        report_bug(&plain, &error_type, call, path);
    }
    LlmApiAnswer::Proxy(Box::new(ProxyException::new(ProxyExceptionInit {
        message: call
            .redactor
            .redact_internal_details(strip_bug_report_notice(&plain.message)),
        error_type,
        param: carried(plain.param),
        code: ExceptionCode::Status(i64::from(code)),
        headers,
        openai_code: plain.openai_code,
        provider_specific_fields: plain.provider_specific_fields,
    })))
}

// should_report_bug, then bug_report_notice(build_proxy_bug_report(e, call_type=allowlisted(path), ...)) at error
fn report_bug(plain: &PlainFailure, error_type: &str, call: &FailureCall<'_>, path: Option<&str>) {
    let facts = FailureFacts {
        message: &plain.message,
        exception_type: error_type,
        status_code: plain.status,
        param: plain.param.as_deref(),
        database_error: None,
        location: Location::caller(),
    };
    let proxy_call = ProxyCall {
        call_type: path.and_then(known_proxy_route).map(str::to_owned),
        custom_llm_provider: call
            .data
            .get("custom_llm_provider")
            .and_then(JsonValue::as_str)
            .map(str::to_owned),
        stream: call.data.get("stream").and_then(JsonValue::as_bool),
    };
    if let Some(report) = call.notices.report(&facts, proxy_call) {
        tracing::error!("{}", bug_report_notice(&report));
    }
}
