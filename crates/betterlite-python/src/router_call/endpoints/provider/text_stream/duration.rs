use super::{Errors, GenericError, StreamState, TextCompletionError, TextStream};
use betterlite_openai::text_completion_transport::stream::next_chunk;
use betterlite_streaming::stream_chunk_shaping::records::StreamChunk;
use std::{mem, time::Instant};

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
