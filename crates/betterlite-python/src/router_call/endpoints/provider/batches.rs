use super::{
    Answer, GenericError, GenericOutcome, Json, RequestMap, SessionState, collect, convert,
    error::{EndpointError, internal, status},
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
use betterlite_error::openai::{OpenaiExceptionInput, body::OpenaiErrorBody, map_openai_exception};
use betterlite_openai::api::batch_records::WireDecodeLimits;

pub(super) struct Batches {
    batch: BatchCore,
    listing: ListingCore,
    transport: BatchTransport,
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
        })
    }

    pub(super) async fn call(&self, name: &str, mut args: RequestMap) -> Answer {
        let provider: String = convert(
            &args
                .shift_remove("custom_llm_provider")
                .unwrap_or_else(|| Json::Text("openai".to_owned())),
        )?;
        let text = payload(name, &provider, args)?;
        let result = self.send(name, &text, &provider).await?;
        let json = serde_json::from_str(&result).map_err(EndpointError::from)?;
        Ok(GenericOutcome::Json(json))
    }

    async fn send(&self, name: &str, text: &str, provider: &str) -> Result<String, GenericError> {
        match name {
            "acreate_batch" => {
                let input = create_payload(text)
                    .map_err(|source| EndpointError::Invalid(Box::new(source)))?;
                self.batch
                    .create_with(input, CallMode::Async, self.transport.clone())
                    .await
                    .map_err(|error| batch_failure(error, provider))
            }
            "aretrieve_batch" => {
                let input = read_payload(text)
                    .map_err(|source| EndpointError::Invalid(Box::new(source)))?;
                self.batch
                    .retrieve_with(input, CallMode::Async, self.transport.clone())
                    .await
                    .map_err(|error| batch_failure(error, provider))
            }
            "alist_batches" => {
                let input = list_payload(text)
                    .map_err(|source| EndpointError::Invalid(Box::new(source)))?;
                self.listing
                    .list_with(input, ListMode::Async)
                    .await
                    .map_err(|error| listing_failure(error, provider))
            }
            "acancel_batch" => {
                let input = cancel_payload(text)
                    .map_err(|source| EndpointError::Invalid(Box::new(source)))?;
                self.listing
                    .cancel_with(input, ListMode::Async)
                    .await
                    .map_err(|error| listing_failure(error, provider))
            }
            other => Err(GenericError::UnknownCallType(other.to_owned())),
        }
    }
}

fn batch_failure(error: batch::BatchError, provider: &str) -> GenericError {
    match batch::payload_for(&error, provider, None) {
        Some(details) => status(details.status_code, details.message),
        None => internal(error),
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
    let input = OpenaiExceptionInput {
        model: details.model.unwrap_or_default(),
        custom_llm_provider: details.llm_provider,
        error_str: details.message,
        status_code: details.status_code,
        status_code_is_synthesized: false,
        message: None,
        body,
    };
    GenericError::from(map_openai_exception(&input))
}

const OPTIONS: &[&str] = &[
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "timeout",
    "request_timeout",
    "max_retries",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
];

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
    if name == "alist_batches" {
        fields.extend(options);
        fields.extend(collect(&mut args, &["limit", "after"]));
    } else {
        fields.extend(collect(
            &mut args,
            &["batch_id", "model", "extra_headers", "extra_body"],
        ));
        if create {
            fields.extend(collect(
                &mut args,
                &[
                    "input_file_id",
                    "completion_window",
                    "endpoint",
                    "metadata",
                    "output_expires_after",
                ],
            ));
        }
        if name == "acancel_batch" {
            fields.insert("params".to_owned(), Json::Object(options));
            fields = RequestMap::from([("cancel".to_owned(), Json::Object(fields))]);
        } else {
            fields.insert("optional_params".to_owned(), Json::Object(options));
        }
    }
    Ok(serde_json::to_string(&fields).map_err(EndpointError::from)?)
}
