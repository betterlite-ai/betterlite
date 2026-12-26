use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_batch_calls::BatchCall;
use betterlite_sdk::router_call_types::RouterCallType;

use super::Error;
use crate::router_call::convert::{ConvertError, OBJECT, REQUEST, object_text};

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

impl Request {
    pub(super) fn parse(name: &str, body: &str) -> Result<Self, Error> {
        let mut args = object_text(body, REQUEST, OBJECT)?;
        let call = match name {
            "embedding" => Call::Embedding(text(&mut args, "model")?, input(&mut args)?),
            "aembedding" => Call::Aembedding(text(&mut args, "model")?, input(&mut args)?),
            "image_generation" => {
                Call::Image(text(&mut args, "model")?, text(&mut args, "prompt")?)
            }
            "aimage_generation" => {
                Call::Aimage(text(&mut args, "model")?, text(&mut args, "prompt")?)
            }
            "text_completion" => Call::Text(text(&mut args, "model")?, text(&mut args, "prompt")?),
            "atext_completion" => {
                Call::Atext(text(&mut args, "model")?, text(&mut args, "prompt")?)
            }
            "atranscription" => Call::Transcribe(
                text(&mut args, "model")?,
                Json::Text(text(&mut args, "file")?),
            ),
            "aspeech" => Call::Speech(
                text(&mut args, "model")?,
                text(&mut args, "input")?,
                optional(&mut args, "voice")?,
            ),
            "arerank" => Call::Rerank(text(&mut args, "model")?),
            "aadapter_completion" => {
                Call::Adapter(text(&mut args, "model")?, text(&mut args, "adapter_id")?)
            }
            other => Call::Routed(Routed::parse(other, &mut args)?),
        };
        Ok(Self { call, args })
    }
}

impl Routed {
    fn parse(name: &str, args: &mut RequestMap) -> Result<Self, Error> {
        let call = match name {
            "abatch_completion" => chat(args)?,
            "acreate_file" => Self::Batch(BatchCall::File, text(args, "model")?),
            "acreate_batch" => Self::Batch(BatchCall::Create, text(args, "model")?),
            "acancel_batch" => Self::Batch(BatchCall::Cancel, text(args, "model")?),
            "aretrieve_batch" => Self::Retrieve(optional(args, "model")?),
            "avector_store_create" => Self::Vector(optional(args, "model")?),
            "alist_batches" => Self::List(text(args, "model")?),
            other => Self::Factory(RouterCallType::from_name(other)?),
        };
        Ok(call)
    }
}

fn optional(args: &mut RequestMap, field: &'static str) -> Result<Option<String>, ConvertError> {
    match args.shift_remove(field) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(value)) => Ok(Some(value)),
        Some(Json::List(_) | Json::Object(_) | Json::Bool(_) | Json::Number(_)) => {
            Err(ConvertError::Field {
                field,
                expected: "a string",
            })
        }
    }
}

fn text(args: &mut RequestMap, field: &'static str) -> Result<String, ConvertError> {
    optional(args, field)?.ok_or(ConvertError::Field {
        field,
        expected: "a string",
    })
}

fn input(args: &mut RequestMap) -> Result<Json, ConvertError> {
    let Some(value @ (Json::Text(_) | Json::List(_))) = args.shift_remove("input") else {
        return Err(ConvertError::Field {
            field: "input",
            expected: "a string or list",
        });
    };
    Ok(value)
}

fn chat(args: &mut RequestMap) -> Result<Routed, ConvertError> {
    let invalid = || ConvertError::Field {
        field: "models",
        expected: "a list of strings",
    };
    let Some(Json::List(items)) = args.shift_remove("models") else {
        return Err(invalid());
    };
    let mut models = Vec::with_capacity(items.len());
    for item in items {
        let Json::Text(name) = item else {
            return Err(invalid());
        };
        models.push(name);
    }
    let Some(messages @ Json::List(_)) = args.shift_remove("messages") else {
        return Err(ConvertError::Field {
            field: "messages",
            expected: "a list",
        });
    };
    Ok(Routed::Chat(models, messages))
}
