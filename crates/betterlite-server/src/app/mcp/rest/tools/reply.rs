use betterlite_mcp::{
    client::tools::result::{CallToolResult, ContentBlock, ResourceContents},
    sampling_convert::content::SamplingRole,
    wire_compat::result_conversion::Icon,
};
use betterlite_prompts::arguments::json::Object;
use betterlite_server_guardrails::guardrail_dispatch::hook_errors::convert;
use serde::ser::{Error as _, SerializeMap, SerializeStruct as _};
use serde::{Deserialize, Serialize, Serializer};

// Only REST includes the SDK's null defaults. MCP transports omit absent fields.
pub(super) struct Rest<T>(pub(super) T);

impl Serialize for Rest<CallToolResult> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let result = &self.0;
        let content: Vec<_> = result.content.iter().map(Rest).collect();
        let mut reply = serializer.serialize_struct("CallToolResult", 5)?;
        reply.serialize_field("resultType", "complete")?;
        reply.serialize_field("_meta", &result.meta)?;
        reply.serialize_field("isError", &result.is_error)?;
        reply.serialize_field("structuredContent", &result.structured_content)?;
        reply.serialize_field("content", &content)?;
        reply.end()
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Annotations {
    audience: Option<Vec<SamplingRole>>,
    priority: Option<f64>,
    last_modified: Option<String>,
}

#[derive(Deserialize)]
struct BlockFields {
    annotations: Option<Annotations>,
    #[serde(rename = "_meta")]
    meta: Option<Object>,
}

#[derive(Deserialize)]
struct LinkFields {
    icons: Option<Vec<Icon>>,
    #[serde(flatten)]
    block: BlockFields,
}

#[derive(Deserialize)]
struct Metadata {
    #[serde(rename = "_meta")]
    meta: Option<Object>,
}

impl Serialize for Rest<&ContentBlock> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut block = serializer.serialize_map(None)?;
        let extra = match self.0 {
            ContentBlock::Text(text) => {
                block.serialize_entry("type", "text")?;
                block.serialize_entry("text", &text.text)?;
                &text.extra
            }
            ContentBlock::Image(media) | ContentBlock::Audio(media) => {
                let image = matches!(self.0, ContentBlock::Image(_));
                block.serialize_entry("type", if image { "image" } else { "audio" })?;
                block.serialize_entry("data", &media.data)?;
                block.serialize_entry("mimeType", &media.mime_type)?;
                &media.extra
            }
            ContentBlock::ResourceLink(link) => {
                block.serialize_entry("type", "resource_link")?;
                block.serialize_entry("uri", &link.uri)?;
                block.serialize_entry("name", &link.name)?;
                block.serialize_entry("title", &link.title)?;
                block.serialize_entry("description", &link.description)?;
                block.serialize_entry("mimeType", &link.mime_type)?;
                block.serialize_entry("size", &link.size)?;
                let fields: LinkFields = convert(&link.extra).map_err(S::Error::custom)?;
                let icons = fields
                    .icons
                    .map(|items| items.into_iter().map(Rest).collect::<Vec<_>>());
                block.serialize_entry("icons", &icons)?;
                return finish_block(block, &fields.block);
            }
            ContentBlock::Resource(embedded) => {
                block.serialize_entry("type", "resource")?;
                block.serialize_entry("resource", &Rest(&embedded.resource))?;
                &embedded.extra
            }
        };
        let fields = convert(extra).map_err(S::Error::custom)?;
        finish_block(block, &fields)
    }
}

fn finish_block<M: SerializeMap>(mut block: M, fields: &BlockFields) -> Result<M::Ok, M::Error> {
    block.serialize_entry("annotations", &fields.annotations)?;
    block.serialize_entry("_meta", &fields.meta)?;
    block.end()
}

impl Serialize for Rest<Icon> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut icon = serializer.serialize_struct("Icon", 4)?;
        icon.serialize_field("src", &self.0.src)?;
        icon.serialize_field("mimeType", &self.0.mime_type)?;
        icon.serialize_field("sizes", &self.0.sizes)?;
        icon.serialize_field("theme", &self.0.theme)?;
        icon.end()
    }
}

impl Serialize for Rest<&ResourceContents> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut resource = serializer.serialize_map(None)?;
        resource.serialize_entry("uri", &self.0.uri)?;
        resource.serialize_entry("mimeType", &self.0.mime_type)?;
        if let Some(text) = &self.0.text {
            resource.serialize_entry("text", text)?;
        } else if let Some(blob) = &self.0.blob {
            resource.serialize_entry("blob", blob)?;
        } else {
            return Err(S::Error::custom("a tool resource requires text or blob"));
        }
        let fields: Metadata = convert(&self.0.extra).map_err(S::Error::custom)?;
        resource.serialize_entry("_meta", &fields.meta)?;
        resource.end()
    }
}
