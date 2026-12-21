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
use crate::router_compaction::error::RouterCompactionError;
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
        return Err(CompactionError {
            kind: ErrorKind::Rejected,
            model: model.to_owned(),
            reason: "The compactor must be a regular model group, not an auto-router".to_owned(),
            source: None,
        });
    }
    Ok(())
}

// the count _compactor_model starts from, taken through the port before the selection runs
struct Counted(i64);

#[async_trait]
impl CompactionCounter for Counted {
    async fn count(&self, _request: &SummaryRequest) -> Result<i64, CompactionError> {
        Ok(self.0)
    }
}

// get_model_list for each name, with the native compaction flags of every deployment
async fn candidates<Port: CompactionPort>(port: &Port, names: &[String]) -> Vec<Candidate> {
    let provider = AnthropicCompaction {
        lookup: port.lookup(),
    };
    let mut found = Vec::new();
    for name in names {
        let mut deployments = Vec::new();
        for deployment in port.deployments(name) {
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

// _compactor_model: the configured compactor, else the first candidate that fits, counted over the given request
pub async fn select_compactor<Port: CompactionPort>(
    port: &Port,
    config: &ContextCompactionConfig,
    names: &[String],
    request: &JsonMap,
    older: &SummaryRequest,
) -> Result<Selection, RouterCompactionError<Port::Error>> {
    let needed = port
        .count(request)
        .await
        .map_err(RouterCompactionError::Count)?;
    let configured = config.model.iter().cloned().collect::<Vec<String>>();
    let groups = candidates(
        port,
        if configured.is_empty() {
            names
        } else {
            &configured
        },
    )
    .await;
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

// allow_escalation with a router: arming stays on only when a compactor can take the history
pub struct Escalation<'call, Port> {
    pub port: &'call Port,
    pub prefix: &'call dyn ResponsesPrefix,
    pub messages: Option<&'call [Json]>,
}

pub async fn arm_compaction<Port: CompactionPort, Summary>(
    state: Option<&SharedCompactionState<Summary>>,
    kwargs: &JsonMap,
    arming: Arming<'_>,
    escalation: Option<Escalation<'_, Port>>,
) -> Result<(), RouterCompactionError<Port::Error>> {
    let Some(shared) = state else {
        return Ok(());
    };
    let config = match arming.config {
        Some(ContextCompaction::On(settings)) if !client_managed(kwargs) => Some(settings.clone()),
        Some(ContextCompaction::On(_) | ContextCompaction::Off) | None => None,
    };
    let mut held = shared.lock().unwrap_or_else(PoisonError::into_inner);
    held.config.clone_from(&config);
    held.candidates = arming.candidates;
    held.parent_model.clone_from(&arming.parent_model);
    let (surface, names) = (held.surface, held.candidates.clone());
    drop(held);
    let (Some(escalation), Some(armed)) = (escalation, config) else {
        return Ok(());
    };
    let mut payload = kwargs.clone();
    let model = match arming.parent_model {
        Some(parent) => parent,
        None => field_text(kwargs, "model").unwrap_or_default().to_owned(),
    };
    payload.insert("model".to_owned(), Json::Text(model));
    if let Some(messages) = escalation.messages
        && surface != Some(Surface::Responses)
    {
        payload.insert("messages".to_owned(), Json::List(messages.to_vec()));
    }
    let Some(found_surface) = surface else {
        shared.lock().unwrap_or_else(PoisonError::into_inner).config = None;
        return Ok(());
    };
    match has_compactor(&escalation, &armed, &names, &payload, found_surface).await {
        Ok(()) => Ok(()),
        Err(RouterCompactionError::Compaction(error)) if error.kind == ErrorKind::Unavailable => {
            shared.lock().unwrap_or_else(PoisonError::into_inner).config = None;
            Ok(())
        }
        Err(error) => Err(error),
    }
}

async fn has_compactor<Port: CompactionPort>(
    escalation: &Escalation<'_, Port>,
    config: &ContextCompactionConfig,
    names: &[String],
    payload: &JsonMap,
    surface: Surface,
) -> Result<(), RouterCompactionError<Port::Error>> {
    let input = older(payload, surface, escalation.prefix, config.max_tokens)?;
    let request: JsonMap = read(&input.request, "messages")?;
    select_compactor(escalation.port, config, names, &request, &input.request).await?;
    Ok(())
}
