use std::convert::Infallible;
use std::sync::Arc;
use std::thread;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_error::proxy_exception::body::ProxyErrorBody;
use betterlite_logging::otel::v2_callback::live_span::LiveSpan;
use betterlite_models::decisions::Json as Detail;
use futures_util::FutureExt as _;
use http_body::Body as _;
use serde::Serialize;
use tower::{Layer as _, Service as _};
use tower_http::catch_panic::CatchPanicLayer;

use crate::admin_settings_views::denial::ModelAccessError;
use crate::error_handlers::handlers::{
    http_exception_response, management_problem_response, proxy_exception_response,
};
use crate::error_handlers::request::{ErrorRequest, HttpException, ProxyFailure as Failure};
use crate::error_handlers::unhandled::{UnhandledFailure, unhandled_error_response};
use crate::list_api::problem::ManagementProblem;
use crate::management_envelopes::ProblemDetail;
use crate::request_error_span::ServerSpanLogger;
use crate::state::ServerState;

#[derive(Clone, Debug)]
pub struct ProxyFailure(pub ProxyException);

#[derive(Serialize)]
struct Envelope {
    error: ProxyErrorBody,
}

impl IntoResponse for ProxyFailure {
    fn into_response(self) -> Response {
        let status = self
            .0
            .code
            .parse::<StatusCode>()
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = Envelope {
            error: self.0.to_body(),
        };
        (status, Extension(self), Json(body)).into_response()
    }
}

struct Details {
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    state: Arc<ServerState>,
    span: Option<LiveSpan>,
    logger: Option<Arc<ServerSpanLogger>>,
    otel_v2: bool,
}

impl Details {
    fn panic_response(&self, failure: thread::Result<Infallible>) -> Response {
        let Err(panic) = failure;
        let message = panic
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("panic");
        unhandled_error_response(
            self.request(),
            &UnhandledFailure {
                exception_type: message,
                message,
                cause: None,
            },
        )
    }

    fn request(&self) -> ErrorRequest<'_> {
        ErrorRequest {
            method: &self.method,
            path: self.uri.path(),
            headers: &self.headers,
            span: self.span.clone(),
            span_logger: self.logger.as_deref(),
            otel_v2: self.otel_v2,
            notices: &self.state.proxy_diagnostics.notices,
            include_call_id_in_error_body: self
                .state
                .config
                .sections
                .error_body_call_id
                .include_call_id_in_error_body,
        }
    }
}

pub(crate) fn catch(
    State((state, otel_v2)): State<(Arc<ServerState>, bool)>,
    mut request: Request,
    next: Next,
) -> impl Future<Output = Response> + Send {
    let details = Arc::new(Details {
        state,
        otel_v2,
        method: request.method().clone(),
        uri: request.uri().clone(),
        headers: request.headers().clone(),
        span: request.extensions().get::<LiveSpan>().cloned(),
        logger: request.extensions().get::<Arc<ServerSpanLogger>>().cloned(),
    });
    request.extensions_mut().insert(Arc::clone(&details));
    let layer = CatchPanicLayer::custom(move |panic| details.panic_response(Err(panic)));
    layer.layer(next).call(request).map(|result| {
        let Ok(response) = result;
        response.into_response()
    })
}

#[derive(Clone, Copy)]
struct MethodMismatch;

pub(crate) fn install(router: Router) -> Router {
    // MethodRouter supplies Allow after its layers return. Mark only its default 405.
    router
        .method_not_allowed_fallback(|| async {
            (StatusCode::METHOD_NOT_ALLOWED, Extension(MethodMismatch))
        })
        .layer(from_fn(rewrite))
}

async fn rewrite(
    Extension(details): Extension<Arc<Details>>,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    let extensions = response.extensions();
    if let Some(denied) = extensions
        .get::<Arc<dyn ModelAccessError + Send + Sync>>()
        .and_then(|error| error.model_access_denial())
    {
        return proxy_exception_response(details.request(), Failure::ModelDenied(denied));
    }
    if let Some(failure) = extensions.get::<ProxyFailure>() {
        return proxy_exception_response(details.request(), Failure::Exception(&failure.0));
    }
    let management = extensions.get::<ProblemDetail>().or_else(|| {
        extensions
            .get::<Arc<ManagementProblem>>()
            .map(|error| &error.0)
    });
    if let Some(problem) = management {
        return management_problem_response(details.request(), problem);
    }
    if is_method_mismatch(&response) {
        let mut headers = response.into_parts().0.headers;
        headers.remove(header::CONTENT_LENGTH);
        return http_exception_response(
            details.request(),
            &HttpException {
                status: StatusCode::METHOD_NOT_ALLOWED,
                detail: Detail::Text("Method Not Allowed".to_owned()),
                headers,
            },
        );
    }
    response
}

fn is_method_mismatch(response: &Response) -> bool {
    let headers = response.headers();
    response.status() == StatusCode::METHOD_NOT_ALLOWED
        && !headers.contains_key(header::CONTENT_TYPE)
        && (headers.contains_key(header::ALLOW)
            || response.extensions().get::<MethodMismatch>().is_some())
        && response.body().size_hint().exact() == Some(0)
}
