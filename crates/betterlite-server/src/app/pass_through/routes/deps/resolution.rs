use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, PoisonError};
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::Request;
use betterlite_config::sections::settings::JsonValue;
use betterlite_secret_managers::oidc::credential_dirs::resolve_oidc_file_path;
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::{
    SecretLookup,
    ports::{OidcHttp, OidcHttpError, OidcRequest, OidcResponse, OidcTokenCache},
};
use tokio::time::timeout;

use super::writes::Writer;
use crate::app::pass_through::PATHS;
use crate::config_fields::error::ConfigFieldError;
use crate::endpoints::passthrough_config_writes::routes::decode_body;

type Environment = BTreeMap<String, String>;

struct Deadline {
    source: Arc<dyn OidcHttp>,
    end: Instant,
}

impl OidcHttp for Deadline {
    fn get(&self, mut request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            let left = self
                .end
                .checked_duration_since(Instant::now())
                .ok_or_else(|| OidcHttpError::Request {
                    message: "header lookup timed out".to_owned(),
                })?;
            request.timeouts.connect = request.timeouts.connect.min(left);
            request.timeouts.read = request.timeouts.read.min(left);
            self.source.get(request).await
        })
    }
}

pub(super) async fn resolve<T, Work>(writer: &Writer, work: Work) -> Result<T, ConfigFieldError>
where
    T: Send + 'static,
    Work:
        FnOnce(Arc<SecretLookup>, Arc<Environment>) -> Result<T, ConfigFieldError> + Send + 'static,
{
    let live = &writer.state.shared.live_secrets;
    let slot = Arc::clone(&writer.lookups)
        .try_acquire_owned()
        .map_err(|_busy| ConfigFieldError::Internal)?;
    let env = Arc::new(live.environment.lock().await.clone());
    let source = Arc::clone(&live.lookup);
    let end = Instant::now()
        .checked_add(writer.lookup_wait)
        .ok_or(ConfigFieldError::Internal)?;
    let job = writer.tasks.spawn_blocking(move || {
        let mut lookup = source.as_ref().clone();
        lookup.oidc_http = Arc::new(Deadline {
            source: Arc::clone(&source.oidc_http),
            end,
        });
        let scoped = Arc::new(lookup);
        let result = work(Arc::clone(&scoped), env);
        if let Some(finished) = Arc::into_inner(scoped) {
            remember(&source.oidc_cache, finished.oidc_cache);
        }
        drop(slot);
        result
    });
    timeout(writer.lookup_wait, job)
        .await
        .map_err(|_elapsed| ConfigFieldError::Internal)?
        .map_err(|_join| ConfigFieldError::Internal)?
}

fn remember(source: &OidcTokenCache, finished: OidcTokenCache) {
    let fetched = finished
        .into_inner()
        .unwrap_or_else(PoisonError::into_inner)
        .into_iter()
        .collect::<BTreeMap<_, _>>();
    let mut cache = source.lock().unwrap_or_else(PoisonError::into_inner);
    for (key, token) in fetched {
        if cache.get(&key).is_none_or(|current| current.1 < token.1) {
            cache.insert(key, token);
        }
    }
}

pub(super) fn check_header_files(
    request: &Request<Bytes>,
    original: &JsonValue,
    environment: &Environment,
) -> Result<(), ConfigFieldError> {
    let [root, ..] = PATHS;
    if (request.uri().path() == root || !original.is_null())
        && let Ok(input) = decode_body(request.body())
    {
        if let Some(headers) = input.headers {
            let values =
                serde_json::to_value(headers).map_err(|_invalid| ConfigFieldError::Internal)?;
            return check_files(&values, environment);
        }
        if request.uri().path() != root {
            return check_files(original, environment);
        }
    }
    Ok(())
}

// A FIFO or device can block read_to_string forever, even after the async deadline.
pub(super) fn check_files(input: &JsonValue, env: &Environment) -> Result<(), ConfigFieldError> {
    if let Some(entries) = input.as_array() {
        for headers in entries.iter().filter_map(|entry| entry.get("headers")) {
            check_files(headers, env)?;
        }
    }
    let Some(headers) = input.as_object() else {
        return Ok(());
    };
    for text in headers.values().filter_map(JsonValue::as_str) {
        let Some((_, reference)) = text.split_once("os.environ/") else {
            continue;
        };
        let name = reference.replace("os.environ/", "");
        let path = if let Some(file) = name.strip_prefix("oidc/file/") {
            Some(resolve_oidc_file_path(file, env).map_err(|_invalid| ConfigFieldError::Internal)?)
        } else if let Some(key) = name.strip_prefix("oidc/env_path/") {
            env.get(key).map(PathBuf::from)
        } else if name.starts_with("oidc/azure/") {
            env.get("AZURE_FEDERATED_TOKEN_FILE").map(PathBuf::from)
        } else {
            None
        };
        if path.is_some_and(|file| !file.is_file()) {
            return Err(ConfigFieldError::Internal);
        }
    }
    Ok(())
}
