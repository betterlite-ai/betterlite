use betterlite_core::api::fine_tuning_read::{
    FineTuningReadInput, FineTuningReadOutcome, FineTuningRetrieveCall,
};
use betterlite_provider::api::fine_tuning_dispatch::failure::TuningFailure;

use super::super::raised::Raised;
use super::{SdkTuning, hidden_params};
use crate::api::fine_tuning_routes::ports::TuningJob;

impl SdkTuning {
    pub(super) async fn read(
        &self,
        input: &FineTuningReadInput,
    ) -> Result<FineTuningReadOutcome, Raised> {
        Box::pin(self.services.read.run(input))
            .await
            .map_err(|error| Raised::from(TuningFailure::Read(error)))
    }

    // aretrieve_fine_tuning_job answers a job; the route reads any other answer as None
    pub(super) async fn retrieved(
        &self,
        call: &FineTuningRetrieveCall,
    ) -> Result<Option<TuningJob>, Raised> {
        let input = FineTuningReadInput::ARetrieve(Box::new(call.clone()));
        let retrieved = match self.read(&input).await? {
            FineTuningReadOutcome::Job(job) => Some(TuningJob {
                job: *job,
                hidden: hidden_params(call.params.api_base.as_deref()),
            }),
            FineTuningReadOutcome::Page(_) => None,
        };
        Ok(retrieved)
    }
}
