use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use serde::{Deserialize, Serialize};

use self::error::{PluginCallError, RoutingPluginError};

pub mod classify;
pub mod error;
pub mod pipeline;
pub mod tier_pick;

mod tests;

// the reply cap the plugin_json parser checks before serde reads a byte of it
pub const MAX_PLUGIN_JSON_BYTES: usize = 0x0010_0000;

// RoutingContext: what one plugin reads and hands back; the next plugin sees the reply
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingContext {
    pub raw_messages: Vec<JsonObject>,
    pub structured_messages: Vec<JsonObject>,
    pub candidate_models: Vec<String>,
    #[serde(default)]
    pub metadata: JsonObject,
    #[serde(default)]
    pub signals: JsonObject,
}

// the messages a caller resolved for the request: as sent, and normalized to chat-completions shape
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginMessages {
    pub raw_messages: Vec<JsonObject>,
    pub structured_messages: Vec<JsonObject>,
}

// ClassifierPlugin.classify's answer: a tier name, None, or a value of another Python type
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Tier(String),
    Declined,
    NotText { type_name: String },
}

// RoutingPlugin.run: the reply is the returned context as JSON bytes, read by parse_plugin_context
#[async_trait]
pub trait RoutingPlugin: Send + Sync {
    async fn run(&self, context: &RoutingContext) -> Result<Vec<u8>, PluginCallError>;
}

#[async_trait]
pub trait ClassifierPlugin: Send + Sync {
    async fn classify(
        &self,
        context: &RoutingContext,
        deadline: Duration,
    ) -> Result<Verdict, PluginCallError>;
}

// one complexity router's own plugins as startup resolved them, in config order
#[derive(Clone)]
pub struct TierPlugins {
    pub plugins: Vec<Arc<dyn RoutingPlugin>>,
    pub classifier: Option<Arc<dyn ClassifierPlugin>>,
    pub classifier_timeout: Duration,
}

// the plugin_json parser: a reply past the cap is refused before it is decoded
pub fn parse_plugin_context(bytes: &[u8]) -> Result<RoutingContext, RoutingPluginError> {
    if bytes.len() > MAX_PLUGIN_JSON_BYTES {
        return Err(RoutingPluginError::ReplyTooLarge {
            size: bytes.len(),
            limit: MAX_PLUGIN_JSON_BYTES,
        });
    }
    serde_json::from_slice(bytes).map_err(|source| RoutingPluginError::Reply { source })
}
