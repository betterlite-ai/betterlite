pub mod arguments;
pub mod error;
pub mod handler;
pub mod records;
pub mod seams;
mod tests;
mod values;

use crate::api::messages_chat_transform::adapter::AnthropicAdapter;

// handler.py L39: the keys the translator already consumed, stripped from the extra_kwargs re-merge.
pub const ANTHROPIC_ONLY_REQUEST_KEYS: [&str; 2] = ["output_config", "safeguards"];

// handler.py L317: the adapter holds no state, so the one instance is a constant.
pub const ANTHROPIC_ADAPTER: AnthropicAdapter = AnthropicAdapter::new();
