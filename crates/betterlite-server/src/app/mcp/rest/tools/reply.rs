use betterlite_mcp::{
    sampling_convert::content::SamplingRole, wire_compat::result_conversion::Theme,
};
use betterlite_prompts::arguments::json::{Json, Object};
use serde::{Deserialize, Serialize};
use serde_json::Number;

// The REST endpoint includes the SDK's null defaults. MCP protocol replies use their own wire model.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ToolReply {
    #[serde(default)]
    result_type: ResultType,
    #[serde(rename = "_meta")]
    meta: Option<Object>,
    #[serde(default)]
    is_error: bool,
    structured_content: Option<Json>,
    content: Vec<Content>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ResultType {
    #[default]
    Complete,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Content {
    Text {
        text: String,
        #[serde(flatten)]
        fields: BlockFields,
    },
    Image(Binary),
    Audio(Binary),
    ResourceLink(Link),
    Resource {
        resource: Resource,
        #[serde(flatten)]
        fields: BlockFields,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Binary {
    data: String,
    mime_type: String,
    #[serde(flatten)]
    fields: BlockFields,
}

#[derive(Deserialize, Serialize)]
struct BlockFields {
    annotations: Option<Annotations>,
    #[serde(rename = "_meta")]
    meta: Option<Object>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Annotations {
    audience: Option<Vec<SamplingRole>>,
    priority: Option<Priority>,
    last_modified: Option<String>,
}

// Number handles the arbitrary-precision representation buffered inside tagged content.
#[derive(Deserialize, Serialize)]
#[serde(try_from = "Number")]
struct Priority(f64);

#[derive(Debug, thiserror::Error)]
enum PriorityError {
    #[error("annotation priority must be a finite number")]
    NonFinitePriority,
}

impl TryFrom<Number> for Priority {
    type Error = PriorityError;

    fn try_from(number: Number) -> Result<Self, Self::Error> {
        number
            .as_f64()
            .map(Self)
            .ok_or(PriorityError::NonFinitePriority)
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Link {
    uri: String,
    name: String,
    title: Option<String>,
    description: Option<String>,
    mime_type: Option<String>,
    size: Option<u64>,
    icons: Option<Vec<Icon>>,
    #[serde(flatten)]
    fields: BlockFields,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Icon {
    src: String,
    mime_type: Option<String>,
    sizes: Option<Vec<String>>,
    theme: Option<Theme>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Resource {
    uri: String,
    mime_type: Option<String>,
    #[serde(rename = "_meta")]
    meta: Option<Object>,
    #[serde(flatten)]
    payload: ResourceData,
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ResourceData {
    Text { text: String },
    Blob { blob: String },
}
