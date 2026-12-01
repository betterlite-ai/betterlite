use betterlite_policy::competitor_enrich::builders::build_competitor_guardrail_definitions;
use betterlite_policy::competitor_enrich::constants::DEFAULT_COMPETITOR_DISCOVERY_MODEL;
use betterlite_policy::competitor_enrich::prompts::build_discovery_prompt;
use betterlite_policy::template_catalog::TemplateRecord;
use indexmap::IndexMap;
use serde::Serialize;

use super::PolicyTemplateState;
use super::calls;
use super::error::EnrichError;
use super::model::CompetitorModelClient;
use super::request::EnrichTemplateRequest;
use super::validate::ValidatedEnrichment;

#[derive(Debug, Serialize)]
pub(crate) struct EnrichResponse {
    #[serde(rename = "guardrailDefinitions")]
    pub(crate) guardrail_definitions: Vec<TemplateRecord>,
    pub(crate) competitors: Vec<String>,
    #[serde(rename = "competitor_variations")]
    pub(crate) competitor_variations: IndexMap<String, Vec<String>>,
}

// enrich_policy_template: the caller's competitors, or the discovery call, then the variations call
pub(super) async fn enrich_body<C>(
    state: &PolicyTemplateState<C>,
    request: &EnrichTemplateRequest,
    validated: &ValidatedEnrichment,
) -> Result<EnrichResponse, EnrichError>
where
    C: CompetitorModelClient,
{
    let model = request
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_COMPETITOR_DISCOVERY_MODEL.to_owned());
    let competitors = match &request.competitors {
        Some(competitors) if !competitors.is_empty() => competitors.clone(),
        _ => {
            let prompt = build_discovery_prompt(
                &validated.prompt,
                &validated.parameter,
                &validated.brand_name,
            );
            calls::discover(&state.client, &prompt, &model, state.settings).await
        }
    };
    let competitor_variations =
        calls::generate_variations(&state.client, &competitors, &model, state.settings).await;
    let guardrail_definitions = build_competitor_guardrail_definitions(
        &validated.definitions,
        &competitors,
        &validated.brand_name,
        &competitor_variations,
    )
    .map_err(EnrichError::Enrichment)?;
    Ok(EnrichResponse {
        guardrail_definitions,
        competitors,
        competitor_variations,
    })
}
