use async_trait::async_trait;
use betterlite_models::decisions::Json;
use chrono::{DateTime, FixedOffset};
use rust_decimal::Decimal;

use super::types::{SuccessError, SuccessMode, SuccessResult};
use crate::fields::payload::StandardLoggingPayload;
use crate::logging_state::LoggingState;

pub trait StandardPayloadBuilder: Send + Sync {
    fn build(
        &self,
        state: &LoggingState,
        response: &Json,
        start_time: DateTime<FixedOffset>,
        end_time: DateTime<FixedOffset>,
    ) -> Option<StandardLoggingPayload>;
}

pub trait StreamAssembler: Send + Sync {
    fn logged_result(
        &self,
        _state: &mut LoggingState,
        result: SuccessResult,
    ) -> Result<SuccessResult, SuccessError> {
        Ok(result)
    }

    fn assemble(
        &self,
        state: &LoggingState,
        result: &SuccessResult,
        mode: SuccessMode,
    ) -> Option<Json>;
}

pub trait SuccessClock: Send + Sync {
    fn now(&self) -> DateTime<FixedOffset>;
}

#[async_trait]
pub trait SuccessCost: Send + Sync {
    async fn response_cost(
        &self,
        state: &mut LoggingState,
        result: &SuccessResult,
    ) -> Option<Decimal>;

    fn hidden_cost(&self, state: &mut LoggingState, result: &SuccessResult, cost: Decimal);
}
