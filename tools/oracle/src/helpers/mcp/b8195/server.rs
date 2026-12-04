use betterlite_mcp::server_record::MCPServer;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Deserialize)]
#[serde(try_from = "Wire")]
pub(super) struct Server {
    pub record: MCPServer,
}

#[derive(Deserialize)]
struct Wire {
    mcp_info: Option<BTreeMap<String, bool>>,
    #[serde(flatten)]
    record: MCPServer,
}

impl TryFrom<Wire> for Server {
    type Error = serde_json::Error;

    fn try_from(mut wire: Wire) -> Result<Self, Self::Error> {
        // RawValue metadata needs a JSON deserializer, not the tagged enum's buffered content.
        wire.record.fields.mcp_info = wire
            .mcp_info
            .map(|info| {
                let text = serde_json::to_string(&info)?;
                serde_json::from_str(&text)
            })
            .transpose()?;
        Ok(Self {
            record: wire.record,
        })
    }
}
