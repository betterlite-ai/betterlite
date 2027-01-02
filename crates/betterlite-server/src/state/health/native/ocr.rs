use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::http::HeaderMap;
use betterlite_models::decisions::Json;
use betterlite_ocr::ocr_config::connection::OcrInputSource;
use betterlite_ocr::ocr_error::{OcrError, OcrSecretError};
use betterlite_ocr::ocr_http::{OcrClient, SecretSource};
use betterlite_ocr::ocr_input::LiteLLMOcrRequest;
use betterlite_server_management::health_probe_modes::response::{
    REGION_HEADER, REMAINING_REQUESTS_HEADER, REMAINING_TOKENS_HEADER,
};
use secrecy::SecretString;
use subtle::ConstantTimeEq as _;

use crate::health_access_and_connections::credential_scope::CONFIG_CONNECTION_FIELDS;
use crate::proxy_router::handle::chat_params;
use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_models::model_registration::JsonObject;
use betterlite_ocr::ocr_route::aocr;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, OcrCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::ocr::aocr_request;
use betterlite_server_ops::health_native_backend::seams::OcrProbeCall;

use super::{reply, status_failure, unclassified};
use crate::api::ocr_wiring::{client, textract_signer};
use crate::health_access_and_connections::visibility::HealthRouter as _;
use crate::health_status_routes::state::CycleCatalog;
use crate::state::ServerState;
use betterlite_ocr::ocr_auth::AwsRequestSigner;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_server_management::health_cycle::ports::ProbeFailure;
use betterlite_server_management::health_probe_settings::model_settings::ModelHealthSettings;

mod tests;

pub(super) struct OcrProbe {
    pub(super) server: Weak<ServerState>,
    pub(super) credentials: Option<Credentials>,
}

pub(super) enum Credentials {
    Startup(usize),
    Textract(Arc<dyn AwsRequestSigner>),
}

pub(super) fn credentials(
    server: &Arc<ServerState>,
    snapshot: Option<&CycleCatalog>,
    id: &str,
    params: &JsonObject,
) -> Result<Option<Credentials>, ProbeFailure> {
    if text(params, "model").is_none_or(|model| !model.starts_with("aws_textract/"))
        && text(params, "custom_llm_provider") != Some("aws_textract")
    {
        return Ok(deployment(server, id, params).map(Credentials::Startup));
    }
    let selected = snapshot.map_or_else(
        || {
            server
                .shared
                .router
                .get()
                .map_or(Ok(None), |router| router.get_deployment(id))
        },
        |catalog| catalog.get_deployment(id),
    );
    let Some(row) = selected.map_err(|error| ProbeFailure::internal(error.to_string()))? else {
        return Ok(None);
    };
    let health = ModelHealthSettings::parse(&row.model_info)
        .map_err(|error| ProbeFailure::internal(error.to_string()))?;
    let mut trusted = row.litellm_params;
    if let Some(overrides) = health.params {
        trusted.extend(overrides);
    }
    if let Some(model) = health.model {
        trusted.insert("model".to_owned(), Json::Text(model));
    }
    if !unchanged(&trusted, params) {
        return Ok(None);
    }
    let signer = textract_signer(server, &trusted)
        .map_err(|error| ProbeFailure::internal(error.to_string()))?;
    Ok(Some(Credentials::Textract(signer)))
}

impl OcrProbe {
    async fn probe_client(
        &self,
        server: &Arc<ServerState>,
        request: &mut LiteLLMOcrRequest,
    ) -> Result<OcrClient, OcrError> {
        if self.credentials.is_none() {
            if let Some(base) = &mut request.credentials.api_base {
                base.source = OcrInputSource::Request;
            }
            if let Some(key) = &mut request.credentials.api_key {
                key.source = OcrInputSource::Request;
            }
            request.transport.extra_headers_source = OcrInputSource::Request;
        }
        let slot = match &self.credentials {
            Some(Credentials::Startup(slot)) => Some(*slot),
            Some(Credentials::Textract(_)) | None => None,
        };
        let mut ports = client(server, slot, request.config).await?;
        if let Some(Credentials::Textract(signer)) = &self.credentials {
            ports.aws = Arc::clone(signer);
        }
        Ok(ports)
    }
}

struct Exchange {
    secrets: Arc<dyn SecretSource>,
    headers: Mutex<BTreeMap<String, String>>,
}

impl SecretSource for Exchange {
    fn secret(&self, name: &str) -> Result<Option<SecretString>, OcrSecretError> {
        self.secrets.secret(name)
    }

    fn response_headers(&self, headers: &HeaderMap) {
        let mut observed = self.headers.lock().unwrap_or_else(PoisonError::into_inner);
        for name in [
            REGION_HEADER,
            REMAINING_REQUESTS_HEADER,
            REMAINING_TOKENS_HEADER,
        ] {
            if let Some(text) = headers.get(name).and_then(|value| value.to_str().ok()) {
                observed.insert(name.to_owned(), text.to_owned());
            }
        }
    }
}

#[async_trait]
impl OcrProbeCall for OcrProbe {
    async fn ocr(&self, call: OcrCall) -> Result<HealthProbeReply, HealthProbeError> {
        let server = self
            .server
            .upgrade()
            .ok_or(OcrError::Unsupported("the proxy shut down"))
            .map_err(failure)?;
        let mut request = aocr_request(call)?;
        let mut ports = self
            .probe_client(&server, &mut request)
            .await
            .map_err(failure)?;
        let exchange = Arc::new(Exchange {
            secrets: ports.secrets,
            headers: Mutex::default(),
        });
        ports.secrets = Arc::<Exchange>::clone(&exchange);
        let result = Box::pin(aocr(ports, request)).await.map_err(failure)?;
        let headers = result
            .extra
            .get("_hidden_params")
            .and_then(|hidden| transcode(hidden).ok());
        let mut answer = reply(headers.as_ref());
        let mut observed = exchange
            .headers
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        answer.hidden_headers.append(&mut observed);
        drop(observed);
        Ok(answer)
    }
}

fn failure(error: OcrError) -> HealthProbeError {
    match error.http_status_code() {
        Some(status) => status_failure(status, error),
        None => unclassified(error),
    }
}

// Catalog order can change during reload. Credential stores remain indexed by the startup list.
pub(super) fn deployment(server: &ServerState, id: &str, params: &JsonObject) -> Option<usize> {
    let config = &server.config;
    let slot = config
        .model_list
        .iter()
        .zip(generated_ids(config).iter())
        .position(|(row, fallback)| {
            row.model_info.id.as_deref().or(fallback.as_deref()) == Some(id)
        })?;
    let original = chat_params(config, slot)?;
    unchanged(&original, params).then_some(slot)
}

// A caller overriding the destination or credentials cannot borrow the original signer.
fn unchanged(original: &JsonObject, params: &JsonObject) -> bool {
    CONFIG_CONNECTION_FIELDS
        .into_iter()
        .chain(["model", "custom_llm_provider"])
        .all(|name| {
            let before = original.get(name).unwrap_or(&Json::Null);
            let after = params.get(name).unwrap_or(&Json::Null);
            if let (Json::Text(left), Json::Text(right)) = (before, after) {
                bool::from(left.as_bytes().ct_eq(right.as_bytes()))
            } else {
                before == after
            }
        })
}
