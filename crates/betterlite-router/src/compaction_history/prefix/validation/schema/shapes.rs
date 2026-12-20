use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Deserialize;
use serde::de::Error as _;

use super::{CallerProgram, Object};

#[derive(Deserialize)]
#[serde(try_from = "Object")]
pub enum Caller {
    Direct(Box<Object>),
    Program(Box<CallerProgram>),
}

impl TryFrom<Object> for Caller {
    type Error = serde_json::Error;

    fn try_from(object: Object) -> Result<Self, Self::Error> {
        let Some(Json::Text(tag)) = object.0.get("type") else {
            return Err(serde_json::Error::custom("caller type must be a string"));
        };
        match tag.as_str() {
            "direct" => Ok(Self::Direct(Box::new(Object(IndexMap::new())))),
            "program" => {
                let Some(Json::Text(caller_id)) = object.0.get("caller_id") else {
                    return Err(serde_json::Error::custom(
                        "program caller requires a string caller_id",
                    ));
                };
                Ok(Self::Program(Box::new(CallerProgram {
                    caller_id: caller_id.clone(),
                })))
            }
            _ => Err(serde_json::Error::custom(
                "caller type must be direct or program",
            )),
        }
    }
}

#[derive(Deserialize)]
#[serde(try_from = "String")]
pub enum Detail {
    Low,
    High,
    Auto,
    Original,
}

impl TryFrom<String> for Detail {
    type Error = serde_json::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "low" => Ok(Self::Low),
            "high" => Ok(Self::High),
            "auto" => Ok(Self::Auto),
            "original" => Ok(Self::Original),
            _ => Err(serde_json::Error::custom("invalid image detail")),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(try_from = "String")]
pub enum FileDetail {
    #[default]
    Auto,
    Low,
    High,
}

impl TryFrom<String> for FileDetail {
    type Error = serde_json::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "auto" => Ok(Self::Auto),
            "low" => Ok(Self::Low),
            "high" => Ok(Self::High),
            _ => Err(serde_json::Error::custom("invalid file detail")),
        }
    }
}

#[derive(Default)]
pub enum BreakpointMode {
    #[default]
    Explicit,
}

#[derive(Default, Deserialize)]
#[serde(try_from = "Object")]
pub struct Breakpoint {
    pub mode: BreakpointMode,
}

impl TryFrom<Object> for Breakpoint {
    type Error = serde_json::Error;

    fn try_from(object: Object) -> Result<Self, Self::Error> {
        let Some(Json::Text(mode)) = object.0.get("mode") else {
            return Err(serde_json::Error::custom(
                "prompt_cache_breakpoint mode must be a string",
            ));
        };
        match mode.as_str() {
            "explicit" => Ok(Self {
                mode: BreakpointMode::Explicit,
            }),
            _ => Err(serde_json::Error::custom(
                "prompt_cache_breakpoint mode must be explicit",
            )),
        }
    }
}

#[derive(Deserialize)]
pub struct ImageBlock {
    pub detail: Detail,
    pub file_id: Option<String>,
    pub image_url: Option<String>,
    #[serde(default)]
    pub prompt_cache_breakpoint: Breakpoint,
}

#[derive(Deserialize)]
pub struct FileBlock {
    #[serde(default)]
    pub detail: FileDetail,
    #[serde(default)]
    pub file_data: String,
    pub file_id: Option<String>,
    #[serde(default)]
    pub file_url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub prompt_cache_breakpoint: Breakpoint,
}

#[derive(Deserialize)]
pub struct OutputFileBlock {
    #[serde(default)]
    pub detail: FileDetail,
    pub file_data: Option<String>,
    pub file_id: Option<String>,
    pub file_url: Option<String>,
    pub filename: Option<String>,
    pub prompt_cache_breakpoint: Option<Breakpoint>,
}

#[derive(Deserialize)]
pub struct ImageContent {
    pub detail: Option<Detail>,
    pub file_id: Option<String>,
    pub image_url: Option<String>,
    pub prompt_cache_breakpoint: Option<Breakpoint>,
}
