use std::slice;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::AnthropicCompaction;
use betterlite_anthropic::native_compaction::protocol::{
    CompactionParams, NativeCompactionProvider as _,
};
use betterlite_config::sections::router_compaction::{ContextCompaction, ContextCompactionConfig};
use betterlite_models::decisions::Json;

use crate::compaction_executor::is_native_compaction_call;
use crate::compaction_history::blocks::field_text;
use crate::compaction_history::compactor::{
    CompactionCounter, CompactorConfig, ResponsesPrefix, compactor_model,
};
use crate::compaction_history::contracts::{
    Candidate, Deployment, NativeCapability, NativeSupport, Selection, SummaryRequest, Surface,
};
use crate::compaction_history::error::{CompactionError, ErrorKind};
use crate::compaction_state::{SharedCompactionState, client_managed};
use crate::router_compaction::error::{RouterCompactionError, refusal};
use crate::router_compaction::parent::{older, read};
use crate::router_compaction::port::CompactionPort;
use crate::router_predicates::JsonMap;

#[must_use]
pub fn surface_for_call(function_name: &str) -> Option<Surface> {
    match function_name {
        "_acompletion" => Some(Surface::Chat),
        "anthropic_messages" => Some(Surface::Messages),
        "aresponses" => Some(Surface::Responses),
        _ => None,
    }
}

pub fn reject_recursive_compactor(model: &str) -> Result<(), CompactionError> {
    if is_native_compaction_call() {
        let reason = "The compactor must be a regular model group, not an auto-router";
        return Err(refusal(ErrorKind::Rejected, model, reason));
    }
    Ok(())
}

struct Counted(i64);

#[async_trait]
impl CompactionCounter for Counted {
    async fn count(&self, _request: &SummaryRequest) -> Result<i64, CompactionError> {
        Ok(self.0)
    }
}

async fn candidates<Port>(port: &Port, names: &[String], received: &str) -> Vec<Candidate>
where
    Port: CompactionPort,
{
    let provider = AnthropicCompaction {
        lookup: port.lookup(),
    };
    let mut found = Vec::new();
    for name in names {
        let mut deployments = Vec::new();
        for deployment in port.deployments(name, received) {
            let model = field_text(&deployment.litellm_params, "model").unwrap_or_default();
            let params = CompactionParams {
                model,
                custom_llm_provider: field_text(&deployment.litellm_params, "custom_llm_provider"),
            };
            let supported = provider.supports_native_compaction(&params).await;
            let capability = match (
                supported,
                provider.compatible_defaults(&deployment.litellm_params),
            ) {
                (false, _) => NativeCapability::Unsupported,
                (true, false) => NativeCapability::IncompatibleDefaults,
                (true, true) => NativeCapability::Supported,
            };
            deployments.push(Deployment {
                model: model.to_owned(),
                custom_llm_provider: params.custom_llm_provider.map(str::to_owned),
                limits: deployment.limits,
                native: NativeSupport {
                    provider: supported,
                    capability,
                },
            });
        }
        found.push(Candidate {
            model: name.clone(),
            deployments,
        });
    }
    found
}

pub async fn select_compactor<Port>(
    port: &Port,
    config: &ContextCompactionConfig,
    names: &[String],
    request: &JsonMap,
    older: &SummaryRequest,
) -> Result<Selection, RouterCompactionError<Port::Error>>
where
    Port: CompactionPort,
{
    let needed = port
        .count(request)
        .await
        .map_err(RouterCompactionError::Count)?;
    let chosen = config.model.as_ref().map_or(names, slice::from_ref);
    let received = field_text(request, "model").unwrap_or_default();
    let groups = candidates(port, chosen, received).await;
    let selector = CompactorConfig {
        model: config.model.as_deref(),
        max_tokens: older.max_tokens,
    };
    Ok(compactor_model(&selector, &groups, older, &Counted(needed)).await?)
}

pub struct Arming<'arming> {
    pub config: Option<&'arming ContextCompaction>,
    pub candidates: Vec<String>,
    pub parent_model: Option<String>,
}

pub struct Escalation<'call, Port> {
    pub port: &'call Port,
    pub prefix: &'call dyn ResponsesPrefix,
    pub messages: Option<&'call [Json]>,
}

pub async fn arm_compaction<Port, Summary>(
    state: Option<&SharedCompactionState<Summary>>,
    kwargs: &JsonMap,
    arming: Arming<'_>,
    escalation: Option<Escalation<'_, Port>>,
) -> Result<(), RouterCompactionError<Port::Error>>
where
    Port: CompactionPort,
    Summary: Send,
{
    let Some(shared) = state else {
        return Ok(());
    };
    let config = match arming.config {
        Some(ContextCompaction::On(settings)) if !client_managed(kwargs) => Some(settings.clone()),
        Some(ContextCompaction::On(_) | ContextCompaction::Off) | None => None,
    };
    let (surface, names) = {
        let mut held = shared.lock().unwrap_or_else(PoisonError::into_inner);
        held.config.clone_from(&config);
        held.candidates = arming.candidates;
        held.parent_model.clone_from(&arming.parent_model);
        (held.surface, held.candidates.clone())
    };
    let (Some(router), Some(armed)) = (escalation, config) else {
        return Ok(());
    };
    let Some(found_surface) = surface else {
        shared.lock().unwrap_or_else(PoisonError::into_inner).config = None;
        return Ok(());
    };
    let mut payload = kwargs.clone();
    let model = arming
        .parent_model
        .unwrap_or_else(|| field_text(kwargs, "model").unwrap_or_default().to_owned());
    payload.insert("model".to_owned(), Json::Text(model));
    match router
        .has_compactor(&armed, &names, payload, found_surface)
        .await
    {
        Ok(()) => Ok(()),
        Err(RouterCompactionError::Compaction(error)) if error.kind == ErrorKind::Unavailable => {
            shared.lock().unwrap_or_else(PoisonError::into_inner).config = None;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

impl<Port: CompactionPort> Escalation<'_, Port> {
    async fn has_compactor(
        &self,
        config: &ContextCompactionConfig,
        names: &[String],
        mut payload: JsonMap,
        surface: Surface,
    ) -> Result<(), RouterCompactionError<Port::Error>> {
        if let Some(messages) = self.messages
            && surface != Surface::Responses
        {
            payload.insert("messages".to_owned(), Json::List(messages.to_vec()));
        }
        let input = older(&payload, surface, self.prefix, config.max_tokens)?;
        let request: JsonMap = read(&input.request, "messages")?;
        select_compactor(self.port, config, names, &request, &input.request).await?;
        Ok(())
    }
}
