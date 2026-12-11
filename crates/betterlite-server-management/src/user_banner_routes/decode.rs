use super::model::{Banner, Update};
use serde::de::DeserializeOwned;

#[derive(Clone, Copy)]
pub enum InputKind {
    Update,
    Stored,
}

#[derive(Debug, thiserror::Error)]
pub enum BannerInputError {
    #[error("invalid banner: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid banner field: {0}")]
    Field(#[from] serde_path_to_error::Error<serde_json::Error>),
    #[error("banner must be an object")]
    NotAnObject,
    #[error("message exceeds 4000 Unicode codepoints")]
    MessageLength,
    #[error("message must contain non-whitespace when enabled")]
    EmptyMessage,
    #[error("banner input exceeds the body limit")]
    BodyLimit,
}

pub const BODY_LIMIT: usize = 0x0010_0000;

pub fn decode_user_banner_input(bytes: &[u8], kind: InputKind) -> Result<Banner, BannerInputError> {
    match kind {
        InputKind::Update => parse(bytes, kind),
        InputKind::Stored => Ok(parse(bytes, kind).unwrap_or_default()),
    }
}

fn parse(bytes: &[u8], kind: InputKind) -> Result<Banner, BannerInputError> {
    if bytes.len() > BODY_LIMIT {
        return Err(BannerInputError::BodyLimit);
    }
    let stored: Option<String> = match kind {
        InputKind::Update => None,
        InputKind::Stored => serde_json::from_slice(bytes).ok(),
    };
    let input = stored.as_deref().map_or(bytes, str::as_bytes);
    // Serde structs also accept sequences; these endpoints declare JSON objects only.
    if input.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(BannerInputError::NotAnObject);
    }
    let banner = match kind {
        InputKind::Update => {
            let update: Update = record(input)?;
            Banner {
                enabled: update.enabled,
                message: update.message,
                severity: update.severity,
                revision: String::new(),
            }
        }
        InputKind::Stored => record(input)?,
    };
    if banner.message.chars().count() > 4000 {
        return Err(BannerInputError::MessageLength);
    }
    if banner.enabled && banner.message.trim().is_empty() {
        return Err(BannerInputError::EmptyMessage);
    }
    Ok(banner)
}

fn record<T>(bytes: &[u8]) -> Result<T, BannerInputError>
where
    T: DeserializeOwned,
{
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let record = serde_path_to_error::deserialize(&mut decoder)?;
    decoder.end()?;
    Ok(record)
}
