use betterlite_policy::competitor_enrich::builders::build_guardrail_definitions;
use betterlite_policy::competitor_enrich::constants::DEFAULT_DISCOVERY_MODEL;
use betterlite_policy::template_catalog::TemplateRecord;
use futures_util::{Stream, StreamExt as _};
use indexmap::IndexMap;
use serde::Serialize;

use betterlite_server_management::shared_stream::call::StreamAbort;
use betterlite_server_management::shared_stream::sse::Emitted;

use super::PolicyTemplateState;
use super::calls;
use super::error::EnrichError;
use super::model::CompetitorModelClient;
use super::request::EnrichTemplateRequest;
use super::stream::{EnrichEvent, event};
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
        .unwrap_or_else(|| DEFAULT_DISCOVERY_MODEL.to_owned());
    let competitors = match &request.competitors {
        Some(competitors) if !competitors.is_empty() => competitors.clone(),
        _ => {
            calls::discover(
                &state.client,
                &validated.discovery_prompt,
                &model,
                state.settings,
            )
            .await
        }
    };
    let competitor_variations =
        calls::generate_variations(&state.client, &competitors, &model, state.settings).await;
    let guardrail_definitions = build_guardrail_definitions(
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

// the tail of _stream_competitor_events: the two statuses, the variations call and the done event
pub(super) fn finish_events<'state, C>(
    state: &'state PolicyTemplateState<C>,
    model: &'state str,
    competitors: Vec<String>,
    validated: &'state ValidatedEnrichment,
) -> impl Stream<Item = Result<Emitted, StreamAbort>> + Send + Unpin + 'state
where
    C: CompetitorModelClient + 'state,
{
    async_stream::stream! {
        yield Ok(event(&EnrichEvent::Status {
            message: format!(
                "Generating alternate spellings for {} competitors...",
                competitors.len()
            ),
        }));
        let variations =
            calls::generate_variations(&state.client, &competitors, model, state.settings).await;
        let total = variations.values().map(Vec::len).sum::<usize>();
        yield Ok(event(&EnrichEvent::Status {
            message: format!("Building guardrail definitions with {total} variations..."),
        }));
        let definitions = match build_guardrail_definitions(
            &validated.definitions,
            &competitors,
            &validated.brand_name,
            &variations,
        ) {
            Ok(definitions) => definitions,
            Err(error) => {
                tracing::error!("the enrich definitions could not be built: {error}");
                yield Ok(event(&EnrichEvent::Error { message: error.to_string() }));
                return;
            }
        };
        yield Ok(event(&EnrichEvent::Done(Box::new(EnrichResponse {
            guardrail_definitions: definitions,
            competitors,
            competitor_variations: variations,
        }))));
    }
    .boxed()
}
