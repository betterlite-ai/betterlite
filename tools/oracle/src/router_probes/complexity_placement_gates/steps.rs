use std::mem::take;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::complexity_placement_gates as gate_section;
use betterlite_prompts::message_content::Message;
use betterlite_router::complexity_placement_gates::PlacementTierPicker;
use betterlite_router::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use betterlite_router::complexity_placement_gates::health;
use betterlite_router::complexity_placement_gates::modality;
use betterlite_router::complexity_placement_gates::vision::{Verdict, VisionLookup};

use super::wire::{GateKind, Input, Output, ProbeRecord};
use super::world::{
    GateParts, report, world, world_context, world_gates, world_placement, world_request,
    world_response,
};
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

const EXHAUSTED: &str = "the request has no sample left for this draw";
const BOOKKEEPING: [&str; 3] = [
    "_target_order",
    "_excluded_deployment_ids",
    "_retry_skipped_deployment_ids",
];

// the probe answers vision and eligibility from the case and records every eligibility question
pub(super) struct Probe<'input> {
    input: &'input Input,
    calls: Mutex<Vec<ProbeRecord>>,
}

impl VisionLookup for Probe<'_> {
    fn verdict(&self, model: &str) -> Verdict {
        match self.input.vision.get(model) {
            Some(true) => Verdict::Supported,
            Some(false) => Verdict::Disabled,
            None => Verdict::Unknown,
        }
    }
}

#[async_trait]
impl GroupEligibility for Probe<'_> {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        let mut kwargs = probe.request_kwargs.clone();
        for key in BOOKKEEPING {
            kwargs.shift_remove(key);
        }
        let record = ProbeRecord {
            group: probe.model_group.to_owned(),
            health_check_probe: probe.health_check_probe,
            messages: probe.messages.map(<[Message]>::len),
            native_input: probe.input.cloned(),
            request_kwargs: kwargs,
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(record);
        match self
            .input
            .answers
            .get(probe.model_group)
            .map(String::as_str)
        {
            Some("no_healthy") => Err(EligibilityError::NoHealthyDeployments {
                model_group: probe.model_group.to_owned(),
            }),
            Some("unknown") => Err(EligibilityError::Unknown {
                model_group: probe.model_group.to_owned(),
                message: "the probe failed".to_owned(),
            }),
            Some(_) | None => Ok(true),
        }
    }
}

impl<'input> Probe<'input> {
    pub(super) const fn new(input: &'input Input) -> Self {
        Self {
            input,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) async fn output(
        &self,
        random: &mut InjectedRandom<'_>,
    ) -> Result<Output, OperationError> {
        let state = world(self.input)?;
        let context = world_context(&state);
        let placement = world_placement(&state, &context, self.input.default_model.as_deref());
        let picker = PlacementTierPicker {
            placement: &placement,
        };
        let config = gate_section::Config {
            modality_routing: self.input.modality_routing.0,
            modality_pin_override: self.input.modality_pin_override.0,
        };
        let parts = GateParts {
            world: &state,
            placement: &placement,
            picker: &picker,
        };
        let gates = world_gates(self, self, parts, config, self.input.plugins.0);
        let mut kwargs = self.input.request_kwargs.clone();
        let request = world_request(self.input, &state, &mut kwargs);
        let response = world_response(self.input);
        let result = match self.input.gate {
            GateKind::Modality => modality::gate_modality(&gates, response, request, random).await,
            GateKind::Health => health::gate_health(&gates, response, request, random).await,
        };
        if random.exhausted {
            return Err(OperationError::SamplesExhausted {
                message: EXHAUSTED.to_owned(),
            });
        }
        Ok(report(
            result,
            &self.input.response.model,
            kwargs,
            take(&mut *self.calls.lock().unwrap_or_else(PoisonError::into_inner)),
        ))
    }
}
