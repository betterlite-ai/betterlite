use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::config::GenerationConfig;
use super::content::Content;
use super::enums::{ResponseModality, ThinkingSummaries};
use super::json::Json;
use super::status::InteractionStatus;
use super::tools::Tool;
use super::usage::Usage;

fn default_object() -> String {
    "interaction".to_owned()
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Interaction {
    pub model: Option<String>,
    pub agent: Option<String>,
    pub id: String,
    pub status: InteractionStatus,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub outputs: Option<Vec<Content>>,
    pub system_instruction: Option<String>,
    pub tools: Option<Vec<Tool>>,
    pub background: Option<bool>,
    #[serde(default = "default_object")]
    pub object: String,
    pub usage: Option<Usage>,
    pub response_modalities: Option<Vec<ResponseModality>>,
    // response_format is the OpenAPI schema the caller supplied, kept as given
    pub response_format: Option<Json>,
    pub response_mime_type: Option<String>,
    pub previous_interaction_id: Option<String>,
    pub input: Option<InteractionInput>,
    pub generation_config: Option<GenerationConfig>,
    pub agent_config: Option<AgentConfig>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "type")]
pub enum AgentConfig {
    #[serde(rename = "dynamic")]
    Dynamic,
    #[serde(rename = "deep-research")]
    DeepResearch(DeepResearchAgentConfig),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct DeepResearchAgentConfig {
    pub thinking_summaries: Option<ThinkingSummaries>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionInput {
    Text(String),
    Content(Content),
    // a step carries the type tag a turn lacks, so it is tried before the turn
    Step(InteractionStep),
    Turn(Turn),
    ContentList(Vec<Content>),
    ItemList(InteractionItemList),
    TurnList(Vec<Turn>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionStepKind {
    UserInput,
    ModelOutput,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct InteractionStep {
    #[serde(rename = "type")]
    pub kind: InteractionStepKind,
    pub content: Option<InteractionStepContent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionStepContent {
    Text(String),
    Content(Content),
    ContentList(Vec<Content>),
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum InteractionInputItem {
    Content(Content),
    Step(InteractionStep),
    Turn(Turn),
}

// a list of only turns stays a TurnList, so this form takes the lists that mix in content or steps
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(try_from = "Vec<InteractionInputItem>")]
pub struct InteractionItemList(pub Vec<InteractionInputItem>);

#[derive(Debug, Error)]
#[error("an input list of only turns is a turn list")]
pub struct TurnOnlyList;

impl TryFrom<Vec<InteractionInputItem>> for InteractionItemList {
    type Error = TurnOnlyList;

    fn try_from(items: Vec<InteractionInputItem>) -> Result<Self, Self::Error> {
        if items
            .iter()
            .all(|item| matches!(item, InteractionInputItem::Turn(_)))
        {
            return Err(TurnOnlyList);
        }
        Ok(Self(items))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Turn {
    pub role: Option<String>,
    pub content: Option<TurnContent>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum TurnContent {
    Text(String),
    Content(Vec<Content>),
}
