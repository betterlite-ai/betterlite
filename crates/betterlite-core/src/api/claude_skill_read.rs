use betterlite_anthropic::skills::wire::{ListSkillsResponse, Skill};
use betterlite_models::decisions::Json;
use serde::{Deserialize, Serialize};
use serde_json::Number;

use crate::api::claude_skill_write::ClaudeSkillWriteInput;

#[derive(Debug, Default, Deserialize)]
pub struct ClaudeSkillReadInput {
    pub limit: Option<i64>,
    pub after_id: Option<String>,
    pub before_id: Option<String>,
    #[serde(flatten)]
    pub call: ClaudeSkillWriteInput,
}

#[derive(Debug)]
pub struct Pagination {
    pub limit: i64,
    pub after_id: Option<String>,
    pub before_id: Option<String>,
}

impl ClaudeSkillReadInput {
    #[must_use]
    pub fn list(mut self, page: Pagination) -> ClaudeSkillWriteInput {
        let limit = self.limit.unwrap_or(page.limit);
        let fields = &mut self.call.fields;
        fields.insert("limit".to_owned(), Json::Number(Number::from(limit)));
        if let Some(after) = self.after_id.or(page.after_id) {
            fields.insert("after_id".to_owned(), Json::Text(after));
        }
        if let Some(before) = self.before_id.or(page.before_id) {
            fields.insert("before_id".to_owned(), Json::Text(before));
        }
        self.call
    }

    #[must_use]
    pub fn get(mut self, skill_id: String) -> ClaudeSkillWriteInput {
        self.call
            .fields
            .insert("skill_id".to_owned(), Json::Text(skill_id));
        self.call
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum ClaudeSkillReadResult {
    List(ListSkillsResponse),
    Get(Skill),
}
