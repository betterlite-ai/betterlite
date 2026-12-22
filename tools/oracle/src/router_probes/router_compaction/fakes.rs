use std::convert::Infallible;
use std::future::{Future, pending, ready};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_anthropic::native_compaction::anthropic::ModelInfoLookup;
use betterlite_anthropic::native_compaction::protocol::{CompactionProtocol, Mapping};
use betterlite_config::sections::router_compaction::ContextCompactionConfig;
use betterlite_context::local_ttl_cache::dual::DualLocalCache;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_logging::logging_privacy::PrivacyContext;
use betterlite_models::decisions::Json;
use betterlite_router::compaction_history::contracts::{ModelLimits, Surface};
use betterlite_router::compaction_history::prefix::CachedPrefix;
use betterlite_router::compaction_state::{SharedCompactionState, initialize_compaction_state};
use betterlite_router::router_compaction::port::{
    CompactionPort, CompactorDeployment, SummaryDispatch,
};
use betterlite_router::router_compaction::summary::Summary;
use betterlite_router::router_predicates::JsonMap;
use indexmap::IndexMap;
use serde_json::Number;

use crate::router_probes::error::OperationError;
use crate::router_probes::router_compaction::wire::Request;

// the Router fake: one compactor group, the cost map's native flags and a character counter
pub(super) struct ProbePort {
    compactor: CompactorDeployment,
    native: Vec<String>,
}

impl ModelInfoLookup for ProbePort {
    type Error = Infallible;

    fn supports_anthropic_compaction(
        &self,
        model: &str,
        _custom_llm_provider: &str,
    ) -> impl Future<Output = Result<Option<bool>, Infallible>> + Send {
        ready(Ok(Some(self.native.iter().any(|native| native == model))))
    }
}

#[async_trait]
impl CompactionPort for ProbePort {
    type Error = serde_json::Error;
    type Lookup = Self;

    fn lookup(&self) -> &Self {
        self
    }

    fn deployments(&self, model_name: &str) -> Vec<CompactorDeployment> {
        if model_name == "compactor" {
            vec![self.compactor.clone()]
        } else {
            Vec::new()
        }
    }

    async fn count(&self, payload: &JsonMap) -> Result<i64, serde_json::Error> {
        let Some(Json::List(messages)) = payload.get("messages") else {
            return Ok(0);
        };
        let total: usize = messages
            .iter()
            .map(|message| {
                if let Json::Object(fields) = message
                    && let Some(Json::Text(text)) = fields.get("content")
                {
                    text.chars().count()
                } else {
                    0
                }
            })
            .sum();
        Ok(i64::try_from(total).unwrap_or(i64::MAX))
    }
}

// router.acompletion: one chat compaction block, or no answer at all when the case has no summary
pub(super) struct ProbeDispatch {
    summary: Option<String>,
    pub(super) seen: Mutex<Option<Mapping>>,
}

#[async_trait]
impl SummaryDispatch for ProbeDispatch {
    type Error = serde_json::Error;

    async fn dispatch(
        &self,
        _protocol: CompactionProtocol,
        payload: &Mapping,
        _privacy: PrivacyContext,
    ) -> Result<Mapping, serde_json::Error> {
        *self.seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(payload.clone());
        let Some(summary) = &self.summary else {
            return pending().await;
        };
        let content = serde_json::to_string(summary)?;
        serde_json::from_str(&format!(
            r#"{{"choices":[{{"message":{{"role":"assistant","content":null,"provider_specific_fields":{{"compaction_blocks":[{{"type":"compaction","signature":"sig","content":{content}}}]}}}}}}]}}"#
        ))
    }
}

fn number(value: &Number, field: &str) -> Result<f64, OperationError> {
    value
        .as_f64()
        .ok_or_else(|| OperationError::InvalidRequest {
            message: format!("the router_compaction probe needs a numeric {field}"),
        })
}

// arm_compaction's state for the complexity router "auto-router" with its one compactor candidate
fn armed(
    request: &Request,
) -> Result<SharedCompactionState<Summary<serde_json::Error>>, OperationError> {
    let state = initialize_compaction_state(None, Surface::Chat);
    {
        let mut held = state.lock().unwrap_or_else(PoisonError::into_inner);
        held.config = Some(ContextCompactionConfig {
            model: None,
            trigger_ratio: number(&request.trigger_ratio, "trigger_ratio")?,
            max_tokens: request.max_tokens,
            timeout_seconds: number(&request.timeout_seconds, "timeout_seconds")?,
        });
        held.candidates = vec!["compactor".to_owned()];
        held.parent_model = Some("auto-router".to_owned());
    }
    Ok(state)
}

pub(super) struct Probe {
    pub(super) port: ProbePort,
    pub(super) dispatch: ProbeDispatch,
    pub(super) prefix: CachedPrefix,
    pub(super) state: SharedCompactionState<Summary<serde_json::Error>>,
    pub(super) payload: JsonMap,
}

pub(super) fn probe(request: &Request) -> Result<Probe, OperationError> {
    let cache = DualLocalCache::with_clock(Arc::new(|| 0.0_f64)).map_err(|source| {
        OperationError::InvalidRequest {
            message: format!("the probe cache could not start: {source}"),
        }
    })?;
    let model = Json::Text(request.compactor_model.clone());
    let compactor = CompactorDeployment {
        litellm_params: IndexMap::from([("model".to_owned(), model)]),
        limits: ModelLimits {
            max_input_tokens: Some(request.compactor_window),
            max_output_tokens: Some(request.compactor_output),
        },
    };
    let mut payload = IndexMap::from([
        ("model".to_owned(), Json::Text(request.model.clone())),
        ("messages".to_owned(), Json::List(request.messages.clone())),
    ]);
    payload.extend(request.extra.clone());
    Ok(Probe {
        port: ProbePort {
            compactor,
            native: request.native.clone(),
        },
        dispatch: ProbeDispatch {
            summary: request.summary.clone(),
            seen: Mutex::new(None),
        },
        // the chat probe never converts Responses input, so the prefix cache only has to exist
        prefix: CachedPrefix {
            cache: Arc::new(cache),
            limits: ApiLimits::default(),
        },
        state: armed(request)?,
        payload,
    })
}
