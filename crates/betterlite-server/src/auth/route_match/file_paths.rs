use crate::api::file_read_route::{PROVIDER_FILE_PATH, PROVIDER_FILES_PATH};
use crate::{api::managed_file_routes::validate_provider_path, error_body::denial_response};
use axum::body::{Body, Bytes, HttpBody as _, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::{http::StatusCode, middleware::Next, response::Response};
use betterlite_config::api::provider_settings_list::SettingsListError::Unset;
use betterlite_config::sections::file_upload_routing::FILES_SETTINGS;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_provider_write::FileWriteError as WriteError;
use betterlite_error::proxy_exception::ProxyException;
use futures_util::stream::once;
use opentelemetry::{Context, context::FutureExt as _};
use std::{collections::BTreeMap, convert::Infallible, future::ready, sync::Arc};
use tokio::sync::OnceCell;

pub(crate) enum ProviderCheck {
    Selected,
    Rejected,
    Upload(bool),
}

pub(crate) fn record(result: ProviderCheck) {
    if let Some(check) = Context::current().get::<Arc<OnceCell<ProviderCheck>>>() {
        let _first_selection = check.set(result);
    }
}

pub(super) struct UnknownPath(Box<ProxyException>, String);

pub(super) fn unknown(request: &Request, route: &str) -> Option<UnknownPath> {
    let matched = request.extensions().get::<MatchedPath>()?;
    match (request.method().as_str(), matched.as_str()) {
        ("GET", PROVIDER_FILES_PATH | PROVIDER_FILE_PATH) | ("POST", PROVIDER_FILES_PATH) => {}
        _ => return None,
    }
    let (name, _) = route.strip_prefix('/')?.split_once("/v1/files")?;
    let refusal = validate_provider_path(Some(name)).err()?;
    Some(UnknownPath(refusal, format!("'{name}'")))
}

impl UnknownPath {
    pub(super) async fn run(self, request: Request, next: Next) -> Response {
        use ProviderCheck::{Rejected, Selected, Upload};
        let check = Arc::new(OnceCell::<ProviderCheck>::new());
        let context = Context::current_with_value(Arc::clone(&check));
        let response = next.run(request).with_context(context).await;
        if response.status() != StatusCode::INTERNAL_SERVER_ERROR {
            return response;
        }
        let provider = self.1;
        let global = FILES_SETTINGS.global;
        let message = match check.get() {
            Some(Rejected) => return denial_response(&self.0),
            Some(Selected) | None => return response,
            Some(Upload(false)) => Unset { global }.to_string(),
            Some(Upload(true)) => {
                WriteError::<Infallible>::UnknownProvider { provider }.to_string()
            }
        };
        let error = batch_error(500, &message).to_body();
        let Ok(expected) = serde_json::to_vec(&BTreeMap::from([("error", error)])) else {
            return response;
        };
        if response.body().size_hint().exact() != u64::try_from(expected.len()).ok() {
            return response;
        }
        let (parts, body) = response.into_parts();
        let other = match to_bytes(body, expected.len()).await {
            Ok(actual) if actual == expected => return denial_response(&self.0),
            Ok(bytes) => Body::from(bytes),
            Err(source) => Body::from_stream(once(ready(Err::<Bytes, _>(source)))),
        };
        Response::from_parts(parts, other)
    }
}
