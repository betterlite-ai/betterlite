use betterlite_mcp::{
    sampling_convert::content::SamplingRole, wire_compat::result_conversion::Theme,
};
use betterlite_prompts::arguments::json::{Json, Object};
use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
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
    #[serde(default, deserialize_with = "priority")]
    priority: Option<f64>,
    last_modified: Option<String>,
}

fn priority<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    // Tagged content buffers arbitrary-precision fractions as maps that f64 cannot read directly.
    Option::<Number>::deserialize(deserializer)?
        .map(f64::deserialize)
        .transpose()
        .map_err(D::Error::custom)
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
