use betterlite_models::decisions::Json;
use serde::Deserialize;
use serde::de::Error as _;

use super::{CallerProgram, Object};

macro_rules! detail_enums {
    (
        $(#[$enum_meta:meta])*
        $name:ident { $( $(#[$variant_meta:meta])* $variant:ident => $text:literal ),* $(,)? }
    ) => {
        $(#[$enum_meta])*
        #[derive(Deserialize)]
        #[serde(try_from = "String")]
        pub enum $name {
            $( $(#[$variant_meta])* $variant, )*
        }

        impl TryFrom<String> for $name {
            type Error = serde_json::Error;

            fn try_from(value: String) -> Result<Self, Self::Error> {
                match value.as_str() {
                    $( $text => Ok(Self::$variant), )*
                    _ => Err(serde_json::Error::custom(concat!(
                        "invalid ",
                        stringify!($name)
                    ))),
                }
            }
        }
    };
}

fn text_field(object: &Object, name: &str, message: &str) -> Result<String, serde_json::Error> {
    let Some(Json::Text(value)) = object.0.get(name) else {
        return Err(serde_json::Error::custom(message));
    };
    Ok(value.clone())
}

#[derive(Deserialize)]
#[serde(try_from = "Object")]
pub enum Caller {
    Direct(Box<Object>),
    Program(Box<CallerProgram>),
}

impl TryFrom<Object> for Caller {
    type Error = serde_json::Error;

    fn try_from(object: Object) -> Result<Self, Self::Error> {
        let tag = text_field(&object, "type", "caller type must be a string")?;
        match tag.as_str() {
            "direct" => Ok(Self::Direct(Box::new(object))),
            "program" => {
                let caller_id = text_field(
                    &object,
                    "caller_id",
                    "program caller requires a string caller_id",
                )?;
                Ok(Self::Program(Box::new(CallerProgram { caller_id })))
            }
            _ => Err(serde_json::Error::custom(
                "caller type must be direct or program",
            )),
        }
    }
}

detail_enums! {
    Detail {
        Low => "low",
        High => "high",
        Auto => "auto",
        Original => "original",
    }
}

detail_enums! {
    #[derive(Default)]
    FileDetail {
        #[default]
        Auto => "auto",
        Low => "low",
        High => "high",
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
        let mode = parse_breakpoint_mode(&object)?;
        Ok(Self { mode })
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

fn parse_breakpoint_mode(object: &Object) -> Result<BreakpointMode, serde_json::Error> {
    let mode = text_field(
        object,
        "mode",
        "prompt_cache_breakpoint mode must be explicit",
    )?;
    if mode.as_str() != "explicit" {
        return Err(serde_json::Error::custom(
            "prompt_cache_breakpoint mode must be explicit",
        ));
    }
    Ok(BreakpointMode::Explicit)
}
