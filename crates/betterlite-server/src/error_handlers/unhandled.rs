use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::panic::Location;

use axum::Json;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::known_proxy_routes::known_proxy_route;
use betterlite_db::database_availability::chain::{Chain, Failure, Origin};
use betterlite_db::database_availability::projection::service_unavailable_error;
use betterlite_db::database_faults::DbError;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_reporting::bug_report::notice::bug_report_notice;
use betterlite_reporting::safe_proxy_config::ProxyCall;
use serde::Serialize;

use crate::api::proxy_endpoint_support::FailureFacts;
use crate::request_error_span::close_error_span;
use crate::tracing_routes::otlp::otlp_error_response;

use super::handlers::proxy_exception_response;
use super::request::{ErrorRequest, ProxyFailure};
use betterlite_logging::logging_metadata::exception::failure_facts;

const MAX_CHAIN_LINKS: usize = 20;
const STATUS_SERVER_ERROR: u16 = 500;

pub struct UnhandledFailure<'failure> {
    pub exception_type: &'failure str,
    pub message: &'failure str,
    pub cause: Option<&'failure (dyn Error + 'static)>,
}

// otel_unhandled_exception_handler: an outage answers B872's 503 through the openai handler, anything else the 500 envelope
#[must_use]
pub fn unhandled_error_response(
    mut request: ErrorRequest<'_>,
    failure: &UnhandledFailure<'_>,
) -> Response {
    if let Some(chain) = failure.cause.and_then(outage_chain) {
        tracing::warn!(
            "Database unavailable during request: {}",
            failure.exception_type
        );
        let exception = service_unavailable_exception(&chain);
        return proxy_exception_response(request, ProxyFailure::Exception(&exception));
    }
    let exception_type = failure.exception_type.replace(['\r', '\n'], "");
    tracing::error!("Unhandled exception in request: {exception_type}");
    let facts = FailureFacts {
        message: failure.message,
        exception_type: failure.exception_type,
        status_code: None,
        param: None,
        database_error: None,
        location: Location::caller(),
    };
    let call = proxy_call(request.path);
    if let Some(report) = request.notices.report(&facts, call) {
        tracing::error!("{}", bug_report_notice(&report));
    }
    let span_facts = failure_facts(
        failure.exception_type,
        failure.message.to_owned(),
        Some(STATUS_SERVER_ERROR),
    );
    close_error_span(
        &mut request.span,
        request.span_logger,
        request.otel_v2,
        STATUS_SERVER_ERROR,
        Some(&span_facts),
    );
    internal_error_response(&request)
}

// the OTLP answer for an OTLP request, otherwise the 500 envelope
fn internal_error_response(request: &ErrorRequest<'_>) -> Response {
    if let Some(response) = otlp_error_response(
        request.method.as_str(),
        request.path,
        request
            .headers
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        StatusCode::INTERNAL_SERVER_ERROR,
        &HeaderMap::new(),
    ) {
        return response;
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(InternalBody {
            error: InternalMessage {
                message: "Internal server error",
                error_type: "internal_server_error",
            },
        }),
    )
        .into_response()
}

// The exception chain with every link in it, so a permanent fault outranks a transient one wherever it sits
fn outage_chain(error: &(dyn Error + 'static)) -> Option<Chain> {
    let mut failures: Vec<Failure> = Vec::new();
    let mut link: Option<&(dyn Error + 'static)> = Some(error);
    for _ in 0..MAX_CHAIN_LINKS {
        let Some(current) = link else {
            break;
        };
        let next = failures.len();
        if let Some(previous) = failures.last_mut() {
            previous.cause = Some(next);
        }
        if let Some(fault) = current.downcast_ref::<DbError>() {
            failures.extend(Chain::from_error(fault).failures);
            break;
        }
        let origin = if current.downcast_ref::<io::Error>().is_some() {
            Origin::Os
        } else {
            Origin::Other
        };
        failures.push(Failure {
            origin,
            message: current.to_string(),
            cause: None,
            context: None,
        });
        link = current.source();
    }
    let chain = Chain { failures };
    chain.find_outage()?;
    Some(chain)
}

fn service_unavailable_exception(chain: &Chain) -> ProxyException {
    let unavailable = service_unavailable_error(chain);
    ProxyException::new(ProxyExceptionInit {
        message: unavailable.message,
        error_type: unavailable.error_type.to_owned(),
        param: Some(unavailable.param.to_owned()),
        code: ExceptionCode::Status(i64::from(unavailable.status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

// allowlisted(request.url.path, KNOWN_PROXY_ROUTES), which is the call type of the bug report
#[must_use]
pub(crate) fn proxy_call(path: &str) -> ProxyCall {
    ProxyCall {
        call_type: known_proxy_route(path).map(str::to_owned),
        custom_llm_provider: None,
        stream: None,
    }
}

#[derive(Serialize)]
struct InternalBody {
    error: InternalMessage,
}

#[derive(Serialize)]
struct InternalMessage {
    message: &'static str,
    #[serde(rename = "type")]
    error_type: &'static str,
}
