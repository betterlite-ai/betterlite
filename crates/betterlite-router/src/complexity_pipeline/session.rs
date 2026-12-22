use std::convert::Infallible;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_openai::chat::ChatMessage;
use rand::{Rng, TryRng};

use crate::cache_cost_routing::PreRoutingResponse;
use crate::complexity_placement_gates::GateRequest;
use crate::complexity_sessions::SessionRouting;
use crate::complexity_sessions::ports::{
    CacheAdjust, CacheAdjustRequest, ClassifyRequest, ClassifyRoute, GateRequest as Replay,
    ResponseGates, SessionRequest,
};

use super::gates::finalize;
use super::route::route;
use super::{ComplexityDecision, JsonMap, Observations, Pipeline, PipelineError};

struct Run<'deps, 'rng> {
    pipeline: &'deps Pipeline<'deps>,
    observations: &'deps Observations<'deps>,
    random: Mutex<&'deps mut (dyn Rng + Send + 'rng)>,
    result: Mutex<Result<Option<JsonMap>, PipelineError>>,
}

// Session replay and fresh routing consume the same draw stream, one draw at a time.
pub(super) struct Draw<'run, 'deps, 'rng>(
    pub(super) &'run Mutex<&'deps mut (dyn Rng + Send + 'rng)>,
);
impl TryRng for Draw<'_, '_, '_> {
    type Error = Infallible;
    fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_next_u32()
    }
    fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_next_u64()
    }
    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Self::Error> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .try_fill_bytes(dst)
    }
}

fn resolve(
    request: &SessionRequest<'_>,
    observations: &Observations<'_>,
) -> Result<Vec<ChatMessage>, PipelineError> {
    let translated;
    let messages = if let Some(original) = request.messages {
        original
    } else if let Some(handler) = observations.handler {
        let kwargs = serde_json::from_value(serde_json::to_value(&*request.request_kwargs)?)?;
        translated = handler.get_structured_messages(&kwargs).unwrap_or_default();
        translated.as_slice()
    } else {
        return Ok(Vec::new());
    };
    Ok(serde_json::from_value(serde_json::to_value(messages)?)?)
}

impl Pipeline<'_> {
    pub async fn classify_and_route(
        &self,
        request: SessionRequest<'_>,
        observations: &Observations<'_>,
        random: &mut (dyn Rng + Send),
    ) -> Result<Option<ComplexityDecision>, PipelineError> {
        let converted: Vec<ChatMessage>;
        let resolved = if let Some(messages) = request.resolved {
            messages
        } else {
            converted = resolve(&request, observations)?;
            converted.as_slice()
        };
        let run = Run {
            pipeline: self,
            observations,
            random: Mutex::new(random),
            result: Mutex::new(Ok(None)),
        };
        let pending = observations
            .compaction
            .map_or(request.compaction_pending, |state| {
                state.pending(request.request_kwargs)
            });
        let input = SessionRequest {
            request_kwargs: &mut *request.request_kwargs,
            resolved: Some(resolved),
            model: request.model,
            messages: request.messages,
            input: request.input,
            specific_deployment: request.specific_deployment,
            out_of_band: request.out_of_band,
            compaction_pending: pending,
        };
        let result = run.execute(input).await?;
        if let Some(kwargs) = run
            .result
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner)?
        {
            *request.request_kwargs = kwargs;
        }
        Ok(result.map(|response| ComplexityDecision {
            original_model: request.model.to_owned(),
            response,
        }))
    }
}

impl Run<'_, '_> {
    async fn execute(
        &self,
        input: SessionRequest<'_>,
    ) -> Result<Option<PreRoutingResponse>, PipelineError> {
        let routing = SessionRouting {
            placement: self.pipeline.gates.placement,
            session: self.pipeline.session,
            turn_settings: self.pipeline.gates.turn_settings,
            cache: self.pipeline.pins,
            classifier: self,
            cache_adjust: self,
            gates: self,
            adaptive: self.pipeline.adaptive.is_some(),
        };
        Ok(Box::pin(routing.pre_route(input, &mut Draw(&self.random))).await?)
    }

    async fn fresh(
        &self,
        mut request: ClassifyRequest<'_>,
    ) -> Result<PreRoutingResponse, PipelineError> {
        let response = route(
            self.pipeline,
            &mut request,
            self.observations,
            &mut Draw(&self.random),
        )
        .await?;
        let gate = GateRequest {
            messages: request.messages,
            input: request.input,
            resolved_messages: request.resolved_messages,
            request_kwargs: request.request_kwargs,
            context_fit: request.context_fit,
            retained_pin: None,
            deadline: self.observations.deadline,
        };
        Ok(finalize(
            self.pipeline.gates,
            self.pipeline.cache_cost,
            response,
            gate,
            &mut Draw(&self.random),
        )
        .await?)
    }
}

#[async_trait]
impl ClassifyRoute for Run<'_, '_> {
    async fn classify_route(&self, request: ClassifyRequest<'_>) -> Option<PreRoutingResponse> {
        if request
            .resolved_messages
            .is_none_or(<[ChatMessage]>::is_empty)
        {
            return None;
        }
        match Box::pin(self.fresh(request)).await {
            Ok(response) => Some(response),
            Err(error) => {
                *self.result.lock().unwrap_or_else(PoisonError::into_inner) = Err(error);
                None
            }
        }
    }
}

// Complete cost and eligibility together while the fresh request still has mutable metadata.
#[async_trait]
impl CacheAdjust for Run<'_, '_> {
    async fn adjust(&self, request: CacheAdjustRequest<'_>) -> Option<PreRoutingResponse> {
        request.response
    }
}

#[async_trait]
impl ResponseGates for Run<'_, '_> {
    async fn gate(&self, response: PreRoutingResponse, request: Replay<'_>) -> PreRoutingResponse {
        let Some(pin) = request.retained_pin else {
            return response;
        };
        let mut kwargs = request.request_kwargs.clone();
        let gate = GateRequest {
            messages: request.messages,
            input: request.input,
            resolved_messages: request.resolved_messages,
            request_kwargs: &mut kwargs,
            context_fit: request.context_fit,
            retained_pin: Some(pin),
            deadline: self.observations.deadline,
        };
        let result = finalize(
            self.pipeline.gates,
            None,
            response.clone(),
            gate,
            &mut Draw(&self.random),
        )
        .await;
        let mut state = self.result.lock().unwrap_or_else(PoisonError::into_inner);
        match result {
            Ok(placed) => {
                *state = Ok(Some(kwargs));
                placed
            }
            Err(error) => {
                *state = Err(PipelineError::Gate(error));
                response
            }
        }
    }
}
