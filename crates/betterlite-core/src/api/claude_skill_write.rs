use betterlite_anthropic::skills::wire::{DeleteSkillResponse, ListSkillsResponse, Skill};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::identity_store::principal::principal_from_key;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Extra;
use serde::{Deserialize, Serialize};

use crate::api::skills::get_delete::call::DEFAULT_SKILLS_PROVIDER;
use crate::api::skills::wiring::lookup::skill_projection;
use crate::skills::search::SkillSearchHit;

#[derive(Debug, Default, Deserialize)]
pub struct Routing {
    pub model: Option<String>,
    pub custom_llm_provider: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ClaudeSkillWriteInput {
    #[serde(flatten)]
    pub routing: Routing,
    #[serde(flatten)]
    pub fields: Extra,
}

#[must_use]
pub fn skill_caller(
    authenticated: Option<&Principal>,
    internal: Option<&UserAPIKeyAuth>,
) -> Option<Principal> {
    authenticated
        .cloned()
        .or_else(|| internal.map(|key| principal_from_key(key, skill_projection(key))))
}

impl ClaudeSkillWriteInput {
    pub fn resolve(&mut self, query: Routing, header: Option<&str>) {
        self.routing.model = self
            .routing
            .model
            .take()
            .or(query.model)
            .or_else(|| header.map(str::to_owned));
        self.routing.custom_llm_provider = self
            .routing
            .custom_llm_provider
            .take()
            .or(query.custom_llm_provider)
            .or_else(|| Some(DEFAULT_SKILLS_PROVIDER.to_owned()));
    }
}

#[derive(Serialize)]
#[serde(untagged)]
pub enum ClaudeSkillWriteResult {
    Created(Skill),
    Deleted(DeleteSkillResponse),
}

#[derive(Serialize)]
#[serde(transparent)]
pub struct SearchPage(pub ListSkillsResponse);

impl TryFrom<Vec<SkillSearchHit>> for SearchPage {
    type Error = serde_json::Error;

    fn try_from(hits: Vec<SkillSearchHit>) -> Result<Self, Self::Error> {
        let mut data = Vec::with_capacity(hits.len());
        for hit in hits {
            let row = hit.skill;
            let created_at: Option<String> =
                serde_json::from_value(serde_json::to_value(row.created_at)?)?;
            let updated_at: Option<String> =
                serde_json::from_value(serde_json::to_value(row.updated_at)?)?;
            data.push(Skill {
                id: row.skill_id,
                created_at: created_at.unwrap_or_default(),
                display_title: row.display_title,
                latest_version: row.latest_version,
                source: row.source,
                r#type: "skill".to_owned(),
                updated_at: updated_at.unwrap_or_default(),
                description: row.description,
                search_score: Some(hit.score),
            });
        }
        Ok(Self(ListSkillsResponse {
            data,
            next_page: None,
            has_more: false,
        }))
    }
}
