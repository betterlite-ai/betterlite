use super::error::FailureContext;
use super::request::InteractionCreateRequest;
use crate::api::api_boundaries::{
    ApiBoundariesInput, ApiLimitError, ApiLimits, EventBoundary, ItemsBoundary, JsonBoundary,
};
use betterlite_error::error::details::ApiDetails;
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_redact::secret::Redactor;
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{self, Write};
pub(crate) enum RequestCheckError {
    Limit(ApiLimitError),
    Encode(serde_json::Error),
}
#[derive(Clone, Copy, Default)]
enum Scan {
    #[default]
    Plain,
    Opened,
    Text,
    Escaped,
}
// serde_json writes into this sink, so an oversized request is measured without ever holding its encoded text in memory
#[derive(Default)]
struct ByteSink {
    bytes: usize,
    items: usize,
    scan: Scan,
}
impl ByteSink {
    fn advance(&mut self, byte: u8) {
        self.scan = match self.scan {
            Scan::Text => match byte {
                b'"' => Scan::Plain,
                b'\\' => Scan::Escaped,
                _ => Scan::Text,
            },
            Scan::Escaped => Scan::Text,
            Scan::Opened => match byte {
                b'}' | b']' => Scan::Plain,
                b'"' => {
                    self.items = self.items.saturating_add(1);
                    Scan::Text
                }
                b'{' | b'[' => {
                    self.items = self.items.saturating_add(1);
                    Scan::Opened
                }
                _ => {
                    self.items = self.items.saturating_add(1);
                    Scan::Plain
                }
            },
            Scan::Plain => match byte {
                b'"' => Scan::Text,
                b',' => {
                    self.items = self.items.saturating_add(1);
                    Scan::Plain
                }
                b'{' | b'[' => Scan::Opened,
                _ => Scan::Plain,
            },
        };
    }
}
impl Write for ByteSink {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buffer.len());
        for &byte in buffer {
            self.advance(byte);
        }
        Ok(buffer.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
pub(crate) fn check_limits(
    request: &InteractionCreateRequest<'_>,
    limits: ApiLimits,
) -> Result<(), RequestCheckError> {
    let headers = header_bytes(&request.extra_headers);
    limits
        .check(ApiBoundariesInput::Event(EventBoundary {
            known_bytes: headers,
        }))
        .map_err(RequestCheckError::Limit)?;
    let measured = measure_payload(request)?;
    limits
        .check(ApiBoundariesInput::Items(ItemsBoundary {
            known_count: measured.items,
        }))
        .map_err(RequestCheckError::Limit)?;
    limits
        .check(ApiBoundariesInput::Json(JsonBoundary {
            known_bytes: measured.bytes,
        }))
        .map_err(RequestCheckError::Limit)?;
    Ok(())
}
fn header_bytes(headers: &BTreeMap<String, String>) -> usize {
    let mut bytes = 0_usize;
    for (name, value) in headers {
        bytes = bytes.saturating_add(name.len()).saturating_add(value.len());
    }
    bytes
}
fn measure_payload(request: &InteractionCreateRequest<'_>) -> Result<ByteSink, RequestCheckError> {
    let mut sink = ByteSink::default();
    add_optional(&mut sink, request.model)?;
    add_optional(&mut sink, request.agent)?;
    add_optional(&mut sink, request.input)?;
    add_optional(&mut sink, request.tools)?;
    add_optional(&mut sink, request.system_instruction)?;
    add_optional(&mut sink, request.generation_config)?;
    add_flags(
        &mut sink,
        [request.stream, request.store, request.background],
    )?;
    add_optional(&mut sink, request.environment)?;
    add_optional(&mut sink, request.response_modalities)?;
    add_optional(&mut sink, request.response_format)?;
    add_optional(&mut sink, request.response_mime_type)?;
    add_optional(&mut sink, request.previous_interaction_id)?;
    serde_json::to_writer(&mut sink, &request.extra_headers).map_err(RequestCheckError::Encode)?;
    add_optional(&mut sink, request.extra_body)?;
    if let Some(timeout) = request.timeout {
        serde_json::to_writer(&mut sink, &timeout.as_secs_f64())
            .map_err(RequestCheckError::Encode)?;
    }
    add_optional(&mut sink, request.custom_llm_provider)?;
    serde_json::to_writer(&mut sink, request.kwargs).map_err(RequestCheckError::Encode)?;
    Ok(sink)
}
fn add_optional<T>(sink: &mut ByteSink, value: Option<&T>) -> Result<(), RequestCheckError>
where
    T: Serialize + ?Sized,
{
    let Some(value) = value else {
        return Ok(());
    };
    serde_json::to_writer(&mut *sink, value).map_err(RequestCheckError::Encode)
}
fn add_flags(sink: &mut ByteSink, flags: [Option<bool>; 3]) -> Result<(), RequestCheckError> {
    for flag in flags {
        if let Some(value) = flag {
            serde_json::to_writer(&mut *sink, &value).map_err(RequestCheckError::Encode)?;
        }
    }
    Ok(())
}
pub(super) fn limit_class(
    error: ApiLimitError,
    context: &FailureContext,
    redactor: &Redactor,
) -> ErrorClass {
    let fields = error.fields();
    let details = ApiDetails {
        context: ErrorContext {
            message: redactor.redact_string(&error.to_string()),
            model: context.model.clone(),
            provider: Some(context.provider.clone()),
            max_retries: None,
            num_retries: None,
            body_type: Some(fields.error_type.to_owned()),
            body_param: Some(fields.param.to_owned()),
            body_code: Some(fields.code.to_owned()),
        },
        status: fields.status,
    };
    ErrorClass::Api(Box::new(details))
}
