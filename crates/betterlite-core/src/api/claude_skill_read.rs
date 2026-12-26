use std::slice;

use betterlite_anthropic::skills::wire::{ListSkillsResponse, Skill};
use betterlite_models::decisions::{Extra, Json};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use serde_json::Number;

use crate::api::claude_skill_write::{ClaudeSkillWriteInput, Routing};

// Read routing fields directly so validation can name a mistyped field before folding it into the call.
#[derive(Deserialize)]
struct Body {
    api_key: Option<SecretString>,
    model: Option<String>,
    custom_llm_provider: Option<String>,
    limit: Option<i64>,
    after_id: Option<String>,
    before_id: Option<String>,
    #[serde(flatten)]
    fields: Extra,
}

#[derive(Debug, Default, Deserialize)]
#[serde(from = "Body")]
pub struct ClaudeSkillReadInput {
    pub api_key: Option<SecretString>,
    pub limit: Option<i64>,
    pub after_id: Option<String>,
    pub before_id: Option<String>,
    pub call: ClaudeSkillWriteInput,
}

impl From<Body> for ClaudeSkillReadInput {
    fn from(body: Body) -> Self {
        Self {
            api_key: body.api_key,
            limit: body.limit,
            after_id: body.after_id,
            before_id: body.before_id,
            call: ClaudeSkillWriteInput {
                routing: Routing {
                    model: body.model,
                    custom_llm_provider: body.custom_llm_provider,
                },
                fields: body.fields,
            },
        }
    }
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

impl ClaudeSkillReadResult {
    // The skills table stores non-null UTC timestamps without offsets. Prisma restores UTC before isoformat().
    #[must_use]
    pub fn hosted(mut self) -> Self {
        let rows = match &mut self {
            Self::List(page) => page.data.as_mut_slice(),
            Self::Get(skill) => slice::from_mut(skill),
        };
        for row in rows {
            row.created_at.push_str("+00:00");
            row.updated_at.push_str("+00:00");
        }
        self
    }
}
