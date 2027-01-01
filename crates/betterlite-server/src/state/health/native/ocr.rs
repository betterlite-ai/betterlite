use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use axum::http::HeaderMap;
use betterlite_models::decisions::Json;
use betterlite_ocr::ocr_config::connection::OcrInputSource;
use betterlite_ocr::ocr_error::OcrSecretError;
use betterlite_ocr::ocr_http::SecretSource;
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
use betterlite_ocr::ocr_error::OcrError;
use betterlite_ocr::ocr_route::aocr;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, OcrCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::ocr::aocr_request;
use betterlite_server_ops::health_native_backend::seams::OcrProbeCall;

use super::{reply, status_failure, unclassified};
use crate::api::ocr_wiring::{client, textract_signer};
use crate::state::ServerState;
use betterlite_ocr::ocr_http::OcrClient;
use betterlite_ocr::ocr_provider::OcrConfigKind;

mod tests;

pub(super) struct OcrProbe {
    pub(super) server: Weak<ServerState>,
    pub(super) credentials: Option<Credentials>,
}

pub(super) enum Credentials {
    Startup(usize),
    Textract(JsonObject),
}

pub(super) fn credentials(
    server: &ServerState,
    trusted: Json,
    params: &JsonObject,
) -> Option<Credentials> {
    match trusted {
        Json::Text(id) => deployment(server, &id, params).map(Credentials::Startup),
        Json::Object(original) => {
            unchanged(&original, params).then_some(Credentials::Textract(original))
        }
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) => None,
    }
}

impl OcrProbe {
    async fn ports(
        &self,
        server: &Arc<ServerState>,
        kind: OcrConfigKind,
    ) -> Result<OcrClient, OcrError> {
        match &self.credentials {
            Some(Credentials::Startup(slot)) => client(server, Some(*slot), kind).await,
            Some(Credentials::Textract(params)) => {
                let mut ports = client(server, None, kind).await?;
                ports.aws = textract_signer(server, params)?;
                Ok(ports)
            }
            None => client(server, None, kind).await,
        }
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
        if self.credentials.is_none() {
            if let Some(base) = &mut request.credentials.api_base {
                base.source = OcrInputSource::Request;
            }
            if let Some(key) = &mut request.credentials.api_key {
                key.source = OcrInputSource::Request;
            }
            request.transport.extra_headers_source = OcrInputSource::Request;
        }
        let mut ports = self.ports(&server, request.config).await.map_err(failure)?;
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
    let generated = generated_ids(config);
    let slot = config
        .model_list
        .iter()
        .zip(generated.iter())
        .position(|(row, fallback)| {
            row.model_info
                .id
                .as_ref()
                .or(fallback.as_ref())
                .is_some_and(|known| known == id)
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
