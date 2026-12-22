use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::complexity_placement_gates::eligibility::{
    EligibilityError, EligibilityProbe, GroupEligibility,
};
use crate::complexity_placement_gates::vision::{Verdict as Vision, VisionLookup};
use crate::complexity_sessions::error::SessionCacheError;
use crate::complexity_sessions::ports::SessionPinCache;
use crate::context_placement::error::PlacementError;
use crate::context_placement::facts::{ModelLimitKey, RouterModelInfo};
use crate::context_placement::request::RequestCounter;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::routing_plugins::error::PluginCallError;
use crate::routing_plugins::{ClassifierPlugin, RoutingContext, RoutingPlugin, Verdict};
use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::ChatMessage;

use super::scenario::{Mode, Scenario};

impl RouterModelInfo for Scenario {
    fn limit(&self, group: &str, _deployment: &DeploymentSpec, _key: ModelLimitKey) -> Option<u64> {
        self.windows.get(group).copied()
    }
}
#[async_trait]
impl RequestCounter for Scenario {
    async fn count(&self, _messages: &[ChatMessage], _text: &str) -> Result<u64, PlacementError> {
        Ok(20)
    }
}
impl VisionLookup for Scenario {
    fn verdict(&self, model: &str) -> Vision {
        Vision::from(Some(self.vision.iter().any(|name| name == model)))
    }
}
#[async_trait]
impl GroupEligibility for Scenario {
    async fn can_serve(&self, probe: EligibilityProbe<'_>) -> Result<bool, EligibilityError> {
        self.probes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(probe.model_group.to_owned());
        Ok(self.unhealthy.as_deref() != Some(probe.model_group))
    }
}
#[async_trait]
impl SessionPinCache for Scenario {
    async fn get(&self, _key: &str) -> Result<Option<Json>, SessionCacheError> {
        Ok(self
            .pin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone())
    }
    async fn set(
        &self,
        _key: &str,
        value: Json,
        _ttl_seconds: u32,
    ) -> Result<(), SessionCacheError> {
        *self.pin.lock().unwrap_or_else(PoisonError::into_inner) = Some(value);
        Ok(())
    }
}
#[async_trait]
impl ClassifierPlugin for Scenario {
    async fn classify(
        &self,
        context: &RoutingContext,
        _deadline: Duration,
    ) -> Result<Verdict, PluginCallError> {
        *self
            .classification
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(context.clone());
        if self.mode == Mode::Cancelled {
            return Err(PluginCallError::Cancelled);
        }
        Ok(Verdict::Declined)
    }
}
pub(super) struct KeepBase(pub(super) Arc<Mutex<Option<RoutingContext>>>);
#[async_trait]
impl RoutingPlugin for KeepBase {
    async fn run(&self, context: &RoutingContext) -> Result<Vec<u8>, PluginCallError> {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(context.clone());
        let mut filtered = context.clone();
        filtered.candidate_models.retain(|name| name == "base");
        serde_json::to_vec(&filtered).map_err(|_error| PluginCallError::Unavailable)
    }
}
