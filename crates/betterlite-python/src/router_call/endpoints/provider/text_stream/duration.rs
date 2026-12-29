use super::{Errors, GenericError, StreamState, TextCompletionError, TextStream};
use betterlite_models::billed_tokens::custom::{CustomTokenUsage, custom_cost};
use betterlite_models::price_fields::values::PricingValues;
use betterlite_openai::text_completion_transport::stream::next_chunk;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use betterlite_streaming::streamed_response_assembly::cost::CostError;
use rust_decimal::Decimal;
use std::{
    mem,
    time::{Duration, Instant},
};

pub(super) fn price(prices: &PricingValues) -> Option<Decimal> {
    if prices.input.input_token.unwrap_or_default() > Decimal::ZERO
        || prices.output.output_token.unwrap_or_default() > Decimal::ZERO
    {
        return None;
    }
    prices
        .other
        .per_second
        .or(prices.input.input_second)
        .or(prices.output.output_second)
}

pub(in crate::router_call::endpoints) fn cost(
    rate: Decimal,
    elapsed: Duration,
) -> Result<Option<Decimal>, CostError> {
    // Even Duration::MAX fits in Decimal at microsecond precision.
    let ms = Decimal::from(elapsed.as_micros()).checked_div(Decimal::from(1_000_u32));
    custom_cost(CustomTokenUsage::default(), None, Some(rate), ms)
        .map(|cost| cost.map(|(_input, output)| output))
        .map_err(|error| CostError {
            message: error.to_string(),
        })
}

impl Errors {
    pub(super) fn check_duration(&self, timer: Option<(Instant, f64)>) -> Result<(), GenericError> {
        if let Some((opened, limit)) = timer
            && opened.elapsed().as_secs_f64() > limit
        {
            let message = format!("Stream exceeded max streaming duration of {limit:?}s");
            return Err(GenericError::from(self.classify(message, Some(408), None)));
        }
        Ok(())
    }
}

impl TextStream {
    pub(super) async fn read_chunk(
        &mut self,
        pump: &mut StreamState<TextCompletionError>,
    ) -> Result<Option<StreamChunk>, GenericError> {
        let first = !mem::replace(&mut self.opened, true);
        self.errors.check_duration(self.duration)?;
        next_chunk(pump)
            .await
            .transpose()
            .map_err(|error| self.errors.iteration(error, first))
    }
}
