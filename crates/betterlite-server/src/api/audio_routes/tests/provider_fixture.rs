use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;

use crate::api::audio_routes::production::support::AudioContext;
use crate::state::ServerState;

// Provider tests exercise one client in isolation, including the TLS fixture whose
// two rows share an id and only its second row has a nonzero weight.
pub(super) struct BoundProvider(pub(super) ServerState);

impl AudioContext for BoundProvider {
    fn resources(&self) -> (&ChatExecutor, Option<&ServerState>) {
        (&self.0.executor, Some(&self.0))
    }

    fn bound(&self, model: &str) -> Option<&ChatDeployment> {
        self.0
            .executor
            .deployments
            .iter()
            .filter(|row| row.model_group == model)
            .max_by_key(|row| row.weight)
    }
}
