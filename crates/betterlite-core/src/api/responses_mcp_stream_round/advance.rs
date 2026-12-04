use super::error::RoundError;
use super::input::BaseIterator;
use super::round::ResponsesMcpStreamRound;
use super::step::{Phase, RoundEvent, RoundStep, SuppliedToolRound};

impl ResponsesMcpStreamRound {
    // _create_follow_up_iterator's continuation: bank the finished round, then resume the next one.
    pub async fn advance(&mut self, supplied: SuppliedToolRound) -> Result<RoundStep, RoundError> {
        let Some(response) = self.collected_response.clone() else {
            self.phase = Phase::Finished;
            return Ok(self.failure_step());
        };
        self.tool_results = supplied.results;
        self.tool_results_for_response = true;
        self.absorb_round(&response);
        if let Some(follow_up) = supplied.follow_up {
            self.base_iterator = Some(BaseIterator::Stream(follow_up));
            self.collected_response = None;
            self.cached_response_id = None;
            self.round_index = self.round_index.saturating_add(1_i64);
            self.phase = Phase::ContinueInitialResponse;
            return self.next_step().await;
        }
        self.base_iterator = None;
        self.stream_error = supplied.failure;
        self.phase = Phase::Finished;
        Ok(self.failure_step())
    }

    // Phase 4's tail: a failed follow-up becomes one error frame, never two.
    fn failure_step(&mut self) -> RoundStep {
        if self.stream_error.is_some() && !self.error_event_emitted {
            self.error_event_emitted = true;
            return RoundStep::Emit(RoundEvent::Base(self.make_stream_error_event()));
        }
        RoundStep::Finished
    }
}
