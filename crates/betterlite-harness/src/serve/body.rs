use std::str::{Utf8Error, from_utf8};

use axum::body::{Body, Bytes};
use futures_util::StreamExt as _;
use serde::de::IgnoredAny;
use serde_json::error::Category;
use thiserror::Error;

use crate::types::JsonObject;

pub const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum BodyError {
    #[error("the request body is not valid UTF-8: {source}")]
    Utf8 {
        #[source]
        source: Utf8Error,
    },
    #[error("the request body is not valid JSON: {source}")]
    Json {
        #[source]
        source: serde_json::Error,
    },
    #[error("request body must be a JSON object")]
    NotObject,
}

impl BodyError {
    #[must_use]
    pub const fn error_type(&self) -> &'static str {
        match self {
            Self::Utf8 { .. } => "UnicodeDecodeError",
            Self::Json { .. } => "JSONDecodeError",
            Self::NotObject => "ValueError",
        }
    }
}

#[derive(Debug, Error)]
pub enum BodyReadError {
    #[error("the request body is larger than 64 MiB")]
    TooLarge,
    #[error("the request body could not be read: {source}")]
    Read {
        #[source]
        source: axum::Error,
    },
}

impl BodyReadError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::TooLarge => 413,
            Self::Read { .. } => 400,
        }
    }

    #[must_use]
    pub const fn error_type(&self) -> &'static str {
        match self {
            Self::TooLarge => "PayloadTooLarge",
            Self::Read { .. } => "ValueError",
        }
    }
}

pub fn parse_request_body(bytes: &[u8]) -> Result<JsonObject, BodyError> {
    let text = from_utf8(bytes).map_err(|source| BodyError::Utf8 { source })?;
    let _validated =
        serde_json::from_str::<IgnoredAny>(text).map_err(|source| BodyError::Json { source })?;
    match serde_json::from_str::<JsonObject>(text) {
        Ok(object) => Ok(object),
        Err(source) => match source.classify() {
            Category::Data => Err(BodyError::NotObject),
            Category::Io | Category::Eof | Category::Syntax => Err(BodyError::Json { source }),
        },
    }
}

pub async fn read_request_body(body: Body) -> Result<Bytes, BodyReadError> {
    let mut stream = body.into_data_stream();
    let mut collected = Vec::new();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|source| BodyReadError::Read { source })?;
        let total = collected.len().saturating_add(bytes.len());
        if total > MAX_BODY_BYTES {
            return Err(BodyReadError::TooLarge);
        }
        collected.extend_from_slice(&bytes);
    }
    Ok(Bytes::from(collected))
}

mod tests;
