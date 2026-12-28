use crate::api::file_read_route::{PROVIDER_FILE_PATH, PROVIDER_FILES_PATH};
use crate::api::managed_file_routes::validate_provider_path;
use crate::error_body::denial_response;
use crate::state::ServerState;
use axum::body::{Body, Bytes, HttpBody as _, to_bytes};
use axum::extract::{MatchedPath, Request};
use axum::http::StatusCode;
use axum::response::Response;
use betterlite_config::api::provider_settings_list::SettingsListError;
use betterlite_config::sections::file_upload_routing::FILES_SETTINGS;
use betterlite_core::api::executed_batch_input::row::batch_error;
use betterlite_core::api::file_provider_write::FileWriteError;
use betterlite_error::proxy_exception::ProxyException;
use futures_util::stream::once;
use std::{collections::BTreeMap, convert::Infallible, future::ready, sync::Arc};

pub(super) struct UnknownPath {
    refusal: Box<ProxyException>,
    provider_error: String,
}

pub(super) fn unknown(request: &Request, route: &str) -> Option<UnknownPath> {
    let matched = request.extensions().get::<MatchedPath>()?;
    let upload = match (request.method().as_str(), matched.as_str()) {
        ("POST", PROVIDER_FILES_PATH) => true,
        ("GET", PROVIDER_FILES_PATH | PROVIDER_FILE_PATH) => false,
        _ => return None,
    };
    let (name, _) = route.strip_prefix('/')?.split_once("/v1/files")?;
    let refusal = validate_provider_path(Some(name)).err()?;
    // Upload looks up the provider in files_settings before converting the name.
    let server = request.extensions().get::<Arc<ServerState>>()?;
    let settings = &server.config.sections.file_upload_routing;
    let provider_error = if upload && settings.files_settings.is_none() {
        SettingsListError::Unset {
            global: FILES_SETTINGS.global,
        }
        .to_string()
    } else {
        FileWriteError::<Infallible>::UnknownProvider {
            provider: format!("'{name}'"),
        }
        .to_string()
    };
    Some(UnknownPath {
        refusal,
        provider_error,
    })
}

impl UnknownPath {
    // The path is only a hint. Let the handler authenticate, apply model overrides and
    // run its hooks first. Only the exact local provider failure becomes a path error.
    pub(super) async fn resolve(self, response: Response) -> Response {
        if response.status() != StatusCode::INTERNAL_SERVER_ERROR {
            return response;
        }
        let failure = batch_error(500, &self.provider_error);
        let Ok(expected) = serde_json::to_vec(&BTreeMap::from([("error", failure.to_body())]))
        else {
            return response;
        };
        if response.body().size_hint().exact() != u64::try_from(expected.len()).ok() {
            return response;
        }
        let (parts, body) = response.into_parts();
        match to_bytes(body, expected.len()).await {
            Ok(actual) if actual == expected => denial_response(&self.refusal),
            Ok(other) => Response::from_parts(parts, Body::from(other)),
            Err(error) => {
                let failed = once(ready(Err::<Bytes, _>(error)));
                Response::from_parts(parts, Body::from_stream(failed))
            }
        }
    }
}
