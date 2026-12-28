use crate::api::file_read_route::{PROVIDER_FILE_PATH, PROVIDER_FILES_PATH};
use crate::api::managed_file_routes::validate_provider_path;
use crate::{error_body::denial_response, state::ServerState};
use axum::body::{Body, Bytes, HttpBody as _, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::{http::StatusCode, middleware::Next, response::Response};
use betterlite_config::api::provider_settings_list::SettingsListError;
use betterlite_config::sections::file_upload_routing::FILES_SETTINGS;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_provider_write::FileWriteError;
use betterlite_error::proxy_exception::ProxyException;
use futures_util::stream::once;
use opentelemetry::{Context, context::FutureExt as _};
use std::sync::{Arc, OnceLock};
use std::{collections::BTreeMap, convert::Infallible, future::ready};

pub(crate) enum ProviderCheck {
    Selected,
    Rejected,
}

pub(crate) fn record(result: ProviderCheck) {
    if let Some(check) = Context::current().get::<Arc<OnceLock<ProviderCheck>>>() {
        check.get_or_init(|| result);
    }
}

pub(super) struct UnknownPath(Box<ProxyException>, Option<String>);

pub(super) fn unknown(request: &Request, route: &str) -> Option<UnknownPath> {
    let matched = request.extensions().get::<MatchedPath>()?;
    let (name, _) = route.strip_prefix('/')?.split_once("/v1/files")?;
    let refusal = validate_provider_path(Some(name)).err()?;
    let upload = match (request.method().as_str(), matched.as_str()) {
        ("GET", PROVIDER_FILES_PATH | PROVIDER_FILE_PATH) => None,
        ("POST", PROVIDER_FILES_PATH) => {
            let server = request.extensions().get::<Arc<ServerState>>()?;
            let settings = &server.config.sections.file_upload_routing;
            Some(if settings.files_settings.is_none() {
                let global = FILES_SETTINGS.global;
                SettingsListError::Unset { global }.to_string()
            } else {
                let provider = format!("'{name}'");
                FileWriteError::<Infallible>::UnknownProvider { provider }.to_string()
            })
        }
        _ => return None,
    };
    Some(UnknownPath(refusal, upload))
}

impl UnknownPath {
    pub(super) async fn run(self, request: Request, next: Next) -> Response {
        let check = Arc::new(OnceLock::<ProviderCheck>::new());
        let context = Context::current_with_value(Arc::clone(&check));
        let response = next.run(request).with_context(context).await;
        if response.status() != StatusCode::INTERNAL_SERVER_ERROR {
            return response;
        }
        let message = match (check.get(), self.1) {
            (Some(ProviderCheck::Rejected), _) => return denial_response(&self.0),
            // Upload checks files_settings before any valid provider reaches the adapter.
            (None, Some(message)) => message,
            (Some(ProviderCheck::Selected), _) | (None, None) => return response,
        };
        let error = batch_error(500, &message).to_body();
        let Ok(expected) = serde_json::to_vec(&BTreeMap::from([("error", error)])) else {
            return response;
        };
        if response.body().size_hint().exact() != u64::try_from(expected.len()).ok() {
            return response;
        }
        let (parts, body) = response.into_parts();
        match to_bytes(body, expected.len()).await {
            Ok(actual) if actual == expected => denial_response(&self.0),
            Ok(other) => Response::from_parts(parts, Body::from(other)),
            Err(source) => {
                let failed = once(ready(Err::<Bytes, _>(source)));
                Response::from_parts(parts, Body::from_stream(failed))
            }
        }
    }
}
