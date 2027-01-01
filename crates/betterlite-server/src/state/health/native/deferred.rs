use super::{Unavailable, unclassified};
use async_trait::async_trait;
use betterlite_server_management::health_probe_modes::calls::{HealthProbeReply, ProbeCall};
use betterlite_server_management::health_probe_modes::error::HealthProbeError;
use betterlite_server_ops::health_native_backend::seams::{
    BatchProbeCall, EmbeddingProbeCall, TextCompletionProbeCall,
};

mod tests;

pub(super) struct UnavailableProbe;

macro_rules! unavailable {
    ($port:ident, $method:ident, $input:ty, $mode:literal) => {
        #[async_trait]
        impl $port for UnavailableProbe {
            async fn $method(&self, _call: $input) -> Result<HealthProbeReply, HealthProbeError> {
                Err(unclassified(Unavailable($mode)))
            }
        }
    };
}

unavailable!(EmbeddingProbeCall, embed, ProbeCall, "embedding");
unavailable!(TextCompletionProbeCall, complete, ProbeCall, "completion");
unavailable!(BatchProbeCall, list_batches, ProbeCall, "batch");
