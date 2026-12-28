use self::Call::{
    Adapter, Aembedding, Aimage, Atext, Embedding, Image, Rerank, Speech, Text, Transcribe,
};
use super::{
    Error,
    destination::check_caller,
    provider::{convert, text_options::bounds::check_body},
};
use crate::router_call::convert::{ConvertError, OBJECT, REQUEST, TextValue, field, object_text};
use betterlite_core::api::batch_provider_create::timeout::HttpTimeout;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_models::decisions::Json;
use betterlite_openai::batches::sdk::{Timeout, TimeoutError, TimeoutPhases};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_types::RouterCallType;
use serde_json::Number;
use std::time::Duration;
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Call {
    Embedding(String, Json),
    Aembedding(String, Json),
    Image(String, String),
    Aimage(String, String),
    Transcribe(String, Json),
    Speech(String, String, Option<String>),
    Rerank(String),
    Text(String, String),
    Atext(String, String),
    Adapter(String, String),
    Routed(Routed),
}
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Routed {
    Chat(Vec<String>, Json),
    Batch(BatchCall, String),
    Retrieve(Option<String>),
    Vector(Option<String>),
    List(String),
    Factory(RouterCallType),
}
#[derive(Debug)]
pub(super) struct Request {
    pub(super) call: Call,
    pub(super) args: RequestMap,
}
pub(in crate::router_call) const fn check_size(body: &str) -> Result<(), ConvertError> {
    if body.len() > TransportLimits::DEFAULT.body_bytes {
        return Err(ConvertError::Field {
            field: REQUEST,
            expected: "at most 16 MiB",
        });
    }
    Ok(())
}

impl Request {
    pub(super) fn parse(name: &str, body: &str) -> Result<Self, Error> {
        check_size(body)?;
        if matches!(name, "text_completion" | "atext_completion") {
            check_body(body)?;
        }
        let mut values = object_text(body, REQUEST, OBJECT)?;
        prepare_args(name, &mut values)?;
        let args = &mut values;
        let model = |fields: &mut RequestMap| text(fields, "model");
        let prompt = |fields: &mut RequestMap| text(fields, "prompt");
        let call = match name {
            "embedding" => Embedding(model(args)?, input(args)?),
            "aembedding" => Aembedding(model(args)?, input(args)?),
            "image_generation" => Image(model(args)?, prompt(args)?),
            "aimage_generation" => Aimage(model(args)?, prompt(args)?),
            "text_completion" => Text(model(args)?, prompt(args)?),
            "atext_completion" => Atext(model(args)?, prompt(args)?),
            "atranscription" => Transcribe(model(args)?, Json::Text(text(args, "file")?)),
            "aspeech" => Speech(model(args)?, text(args, "input")?, optional(args, "voice")?),
            "arerank" => Rerank(model(args)?),
            "aadapter_completion" => Adapter(model(args)?, text(args, "adapter_id")?),
            "abatch_completion" => Call::Routed(chat(args)?),
            "acreate_file" => Call::Routed(Routed::Batch(BatchCall::File, model(args)?)),
            "acreate_batch" => Call::Routed(Routed::Batch(BatchCall::Create, model(args)?)),
            "acancel_batch" => Call::Routed(Routed::Batch(BatchCall::Cancel, model(args)?)),
            "aretrieve_batch" => Call::Routed(Routed::Retrieve(optional(args, "model")?)),
            "avector_store_create" => Call::Routed(Routed::Vector(optional(args, "model")?)),
            "alist_batches" => Call::Routed(Routed::List(model(args)?)),
            other => Call::Routed(Routed::Factory(RouterCallType::from_name(other)?)),
        };
        Ok(Self { call, args: values })
    }
}
pub(in crate::router_call) fn prepare_args(
    name: &str,
    args: &mut RequestMap,
) -> Result<(), ConvertError> {
    check_caller(args)?;
    if name == "moderation" {
        args.retain(|field, value| {
            !matches!(
                (field.as_str(), value),
                ("timeout" | "request_timeout", Json::Object(_))
            )
        });
    }
    if matches!(name, "acreate_batch" | "acancel_batch" | "acreate_file") {
        for field in ["timeout", "request_timeout"] {
            let Some(Json::Object(phases)) = args.get(field) else {
                continue;
            };
            let timeout = routing_timeout(phases, field)?;
            args.insert(field.to_owned(), Json::Number(timeout));
        }
    }
    Ok(())
}
fn routing_timeout(phases: &RequestMap, field: &'static str) -> Result<Number, ConvertError> {
    let invalid = || ConvertError::Field {
        field,
        expected: "a timeout with finite, non-negative phases",
    };
    // A concrete phase struct keeps fractional JSON numbers out of Serde's untagged buffer.
    let http: HttpTimeout = convert(phases).map_err(|_decoding| invalid())?;
    let timeout = Timeout::Phases(TimeoutPhases {
        connect: http.connect,
        read: http.read,
        write: http.write,
        pool: http.pool,
    });
    let deadline = pooled_deadline(&timeout).map_err(|_duration| invalid())?;
    Number::from_f64(deadline.as_secs_f64()).ok_or_else(invalid)
}
pub(super) fn pooled_deadline(timeout: &Timeout) -> Result<Duration, TimeoutError> {
    if let Timeout::Phases(phases) = timeout {
        let others = [phases.connect, phases.write, phases.pool];
        for seconds in others.into_iter().flatten() {
            Duration::try_from_secs_f64(seconds)
                .map_err(|_invalid| TimeoutError::Invalid { seconds })?;
        }
    }
    // The shared client supports one request deadline, taken from the read phase.
    timeout.duration()
}
fn optional(args: &mut RequestMap, key: &'static str) -> Result<Option<String>, ConvertError> {
    let value = field::<TextValue>(args, key)?;
    args.shift_remove(key);
    Ok(value)
}
fn text(args: &mut RequestMap, field: &'static str) -> Result<String, ConvertError> {
    optional(args, field)?.ok_or(ConvertError::Field {
        field,
        expected: "a string",
    })
}
fn input(args: &mut RequestMap) -> Result<Json, ConvertError> {
    if let Some(value @ (Json::Text(_) | Json::List(_))) = args.shift_remove("input") {
        Ok(value)
    } else {
        Err(ConvertError::Field {
            field: "input",
            expected: "a string or list",
        })
    }
}
fn chat(args: &mut RequestMap) -> Result<Routed, ConvertError> {
    let models =
        convert(&args.shift_remove("models")).map_err(|_invalid_models| ConvertError::Field {
            field: "models",
            expected: "a list of strings",
        })?;
    let Some(messages @ Json::List(_)) = args.shift_remove("messages") else {
        return Err(ConvertError::Field {
            field: "messages",
            expected: "a list",
        });
    };
    Ok(Routed::Chat(models, messages))
}
