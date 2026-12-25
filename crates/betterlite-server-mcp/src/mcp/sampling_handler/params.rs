use betterlite_mcp::sampling_convert::messages::SamplingMessage;
use betterlite_mcp::sampling_convert::model_preferences::ModelPreferences;
use betterlite_mcp::sampling_convert::tools::{McpTool, McpToolChoice};
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Deserialize;

// mcp.types.CreateMessageRequestParams as sampling/createMessage sends it; includeContext and task are not read
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMessageRequestParams {
    pub messages: Vec<SamplingMessage>,
    pub max_tokens: i64,
    #[serde(default)]
    pub model_preferences: Option<ModelPreferences>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub temperature: Option<f64>,
    #[serde(default)]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(default)]
    pub metadata: Option<IndexMap<String, Json>>,
    #[serde(default)]
    pub tools: Option<Vec<McpTool>>,
    #[serde(default)]
    pub tool_choice: Option<McpToolChoice>,
}
