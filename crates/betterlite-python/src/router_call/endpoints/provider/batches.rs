mod transport;

use super::fields::{opt_text, reject_remaining, take_text_map};
use super::{
    Answer, GenericError, GenericOutcome, Json, RequestMap, SessionState, collect, convert,
    error::{EndpointError, internal, openai, provider as provider_error, status},
};
use crate::batch_calls::{
    convert::{CallMode, create_payload, read_payload},
    error as batch,
    session::BatchCore,
};
use crate::batch_listing::{
    convert::{CallMode as ListMode, cancel_payload, list_payload},
    error as listing,
    session::ListingCore,
};
use betterlite_config::sections::{Section as _, xai_identity};
use betterlite_core::api::{
    api_boundaries::ApiLimits, batch_provider_create::http::BatchTransport,
};
use betterlite_error::openai::body::OpenaiErrorBody;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::files::error::StatusError;
use betterlite_redact::secret::Redactor;
use std::sync::{Mutex, PoisonError};
use transport::Transport;
pub(super) struct Batches {
    batch: BatchCore,
    listing: ListingCore,
    transport: BatchTransport,
    redactor: Redactor,
}
impl Batches {
    pub(super) fn build(settings: &str, state: &SessionState) -> Result<Self, GenericError> {
        let limits = ApiLimits::default();
        let transport = BatchTransport {
            client: state.client.clone(),
            xai: xai_identity::Raw::default()
                .convert(&state.environment)
                .map_err(internal)?,
            limits: WireDecodeLimits {
                max_json_bytes: limits.max_json_bytes,
                max_event_bytes: limits.max_event_bytes,
                max_items: limits.max_items,
            },
        };
        Ok(Self {
            batch: BatchCore::build(settings).map_err(internal)?,
            listing: ListingCore::build(settings).map_err(internal)?,
            transport,
            redactor: state.redactor.clone(),
        })
    }
    pub(super) async fn call(&self, name: &str, mut args: RequestMap) -> Answer {
        let provider =
            opt_text(&mut args, "custom_llm_provider")?.unwrap_or_else(|| "openai".to_owned());
        let text = payload(name, &provider, args)?;
        let result = self.send(name, &text, &provider).await?;
        let json = serde_json::from_str(&result).map_err(EndpointError::Invalid)?;
        Ok(GenericOutcome::Json(json))
    }
    async fn send(&self, name: &str, text: &str, provider: &str) -> Result<String, GenericError> {
        let rejected = Mutex::new(None);
        let transport = Transport {
            shared: &self.transport,
            rejected: &rejected,
        };
        let result = match name {
            "acreate_batch" => {
                let input = create_payload(text).map_err(EndpointError::Invalid)?;
                self.batch
                    .create_with(input, CallMode::Async, transport)
                    .await
            }
            "aretrieve_batch" => {
                let input = read_payload(text).map_err(EndpointError::Invalid)?;
                self.batch
                    .retrieve_with(input, CallMode::Async, transport)
                    .await
            }
            "alist_batches" => {
                let input = list_payload(text).map_err(EndpointError::Invalid)?;
                let listed = self.listing.list_with(input, ListMode::Async).await;
                return listed.map_err(|error| listing_failure(error, provider));
            }
            "acancel_batch" => {
                let input = cancel_payload(text).map_err(EndpointError::Invalid)?;
                let canceled = self.listing.cancel_with(input, ListMode::Async).await;
                return canceled.map_err(|error| listing_failure(error, provider));
            }
            other => return Err(GenericError::UnknownCallType(other.to_owned())),
        };
        let details = rejected
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        result.map_err(|error| self.batch_failure(error, provider, details))
    }
    fn batch_failure(
        &self,
        error: batch::BatchError,
        provider: &str,
        rejected: Option<StatusError>,
    ) -> GenericError {
        if let Some(details) = rejected {
            return GenericError::from(provider_error(details, "", &self.redactor));
        }
        match batch::payload_for(&error, provider, None) {
            Some(details) => status(details.status_code, details.message),
            None => internal(error),
        }
    }
}
fn listing_failure(error: listing::ListingError, provider: &str) -> GenericError {
    let Some(details) = listing::payload_for(&error, provider, None) else {
        return internal(error);
    };
    let body = details.body.map(|value| OpenaiErrorBody {
        kind: value.error_type,
        param: value.param,
        code: value.code,
        message: None,
        error: None,
    });
    GenericError::from(openai(
        details.model.as_deref().unwrap_or_default(),
        &details.llm_provider,
        details.status_code,
        details.message,
        body,
    ))
}
const OPTIONS: &str = "api_base api_key api_version organization timeout \
request_timeout max_retries vertex_project vertex_location vertex_credentials";
fn payload(name: &str, provider: &str, mut args: RequestMap) -> Result<String, GenericError> {
    let mut fields = RequestMap::new();
    let create = name == "acreate_batch";
    let key = if create {
        "custom_llm_provider"
    } else {
        "provider"
    };
    fields.insert(key.to_owned(), Json::Text(provider.to_owned()));
    let options = collect(&mut args, OPTIONS);
    if matches!(name, "acreate_batch" | "aretrieve_batch") && args.contains_key("extra_headers") {
        let headers = take_text_map(&mut args, "extra_headers")?;
        fields.insert("extra_headers".to_owned(), convert(&headers)?);
    }
    if name == "alist_batches" {
        fields.extend(options);
        fields.extend(collect(&mut args, "limit after"));
        // The OpenAI list client accepts these SDK options without forwarding them.
        for option in ["model", "extra_headers", "extra_body"] {
            args.shift_remove(option);
        }
    } else {
        fields.extend(collect(
            &mut args,
            "batch_id model extra_headers extra_body",
        ));
        if create {
            fields.extend(collect(
                &mut args,
                "input_file_id completion_window endpoint metadata output_expires_after",
            ));
        }
        if name == "acancel_batch" {
            fields.insert("params".to_owned(), Json::Object(options));
            fields = RequestMap::from([("cancel".to_owned(), Json::Object(fields))]);
        } else {
            fields.insert("optional_params".to_owned(), Json::Object(options));
        }
    }
    reject_remaining(&args)?;
    Ok(serde_json::to_string(&fields).map_err(EndpointError::Invalid)?)
}
