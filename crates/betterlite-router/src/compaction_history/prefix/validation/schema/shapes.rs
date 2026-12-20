use betterlite_models::decisions::Json;
use serde::de::Error as _;
use serde::{Deserialize, Serialize, Serializer};

use crate::compaction_history::blocks::field_text;

use super::{CallerProgram, ComputerAction, Object};

macro_rules! detail_enums {
    (
        $(#[$enum_meta:meta])*
        $name:ident { $( $(#[$variant_meta:meta])* $variant:ident => $text:literal ),* $(,)? }
    ) => {
        $(#[$enum_meta])*
        #[derive(Deserialize, Serialize)]
        #[serde(try_from = "String", rename_all = "snake_case")]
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

#[derive(Deserialize)]
#[serde(try_from = "Object")]
pub enum Caller {
    Direct(Box<Object>),
    Program(Box<CallerProgram>),
}

#[derive(Serialize)]
struct DirectCaller {
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
struct ProgramCaller<'caller> {
    #[serde(rename = "type")]
    kind: &'static str,
    caller_id: &'caller str,
}

impl Serialize for Caller {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Direct(_) => DirectCaller { kind: "direct" }.serialize(serializer),
            Self::Program(program) => ProgramCaller {
                kind: "program",
                caller_id: program.caller_id.as_str(),
            }
            .serialize(serializer),
        }
    }
}

impl TryFrom<Object> for Caller {
    type Error = serde_json::Error;

    fn try_from(object: Object) -> Result<Self, Self::Error> {
        let tag = field_text(&object.0, "type");
        if tag == Some("program") {
            let Some(caller_id) = field_text(&object.0, "caller_id") else {
                return Err(serde_json::Error::custom(
                    "program caller requires a string caller_id",
                ));
            };
            return Ok(Self::Program(Box::new(CallerProgram {
                caller_id: caller_id.to_owned(),
            })));
        }
        if tag == Some("direct") {
            return Ok(Self::Direct(Box::new(object)));
        }
        Err(serde_json::Error::custom(
            "caller type must be direct or program",
        ))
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

detail_enums! {
    ClickButton {
        Left => "left",
        Right => "right",
        Wheel => "wheel",
        Back => "back",
        Forward => "forward",
    }
}

detail_enums! {
    #[derive(Default)]
    MessageStatus {
        #[default]
        InProgress => "in_progress",
        Completed => "completed",
        Incomplete => "incomplete",
    }
}

#[derive(Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BreakpointMode {
    #[default]
    Explicit,
}

#[derive(Default, Deserialize, Serialize)]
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

#[derive(Deserialize, Serialize)]
pub struct ImageBlock {
    pub detail: Detail,
    pub file_id: Option<String>,
    pub image_url: Option<String>,
    #[serde(default)]
    pub prompt_cache_breakpoint: Breakpoint,
}

#[derive(Deserialize, Serialize)]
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

#[derive(Deserialize, Serialize)]
pub struct OutputFileBlock {
    #[serde(default)]
    pub detail: FileDetail,
    pub file_data: Option<String>,
    pub file_id: Option<String>,
    pub file_url: Option<String>,
    pub filename: Option<String>,
    pub prompt_cache_breakpoint: Option<Breakpoint>,
}

#[derive(Deserialize, Serialize)]
pub struct ImageContent {
    pub detail: Option<Detail>,
    pub file_id: Option<String>,
    pub image_url: Option<String>,
    pub prompt_cache_breakpoint: Option<Breakpoint>,
}

fn parse_breakpoint_mode(object: &Object) -> Result<BreakpointMode, serde_json::Error> {
    let Some(mode) = field_text(&object.0, "mode") else {
        return Err(serde_json::Error::custom(
            "prompt_cache_breakpoint mode must be explicit",
        ));
    };
    match mode {
        "explicit" => Ok(BreakpointMode::Explicit),
        _ => Err(serde_json::Error::custom(
            "prompt_cache_breakpoint mode must be explicit",
        )),
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(try_from = "Json")]
pub struct ActionField(pub Option<ComputerAction>);

impl TryFrom<Json> for ActionField {
    type Error = serde_json::Error;

    fn try_from(value: Json) -> Result<Self, Self::Error> {
        if matches!(&value, Json::Null) {
            return Err(serde_json::Error::custom(
                "computer action must not be null",
            ));
        }
        let action = serde_json::from_value::<ComputerAction>(serde_json::to_value(value)?)?;
        Ok(Self(Some(action)))
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(try_from = "Vec<Json>")]
pub struct ActionListField(pub Option<Vec<ComputerAction>>);

impl TryFrom<Vec<Json>> for ActionListField {
    type Error = serde_json::Error;

    fn try_from(items: Vec<Json>) -> Result<Self, Self::Error> {
        let actions = serde_json::from_value::<Vec<ComputerAction>>(serde_json::to_value(items)?)?;
        Ok(Self(Some(actions)))
    }
}
