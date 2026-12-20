use async_trait::async_trait;
use betterlite_models::decisions::{HiddenParams, Json};

use crate::router_call_contract::GenericStream;
use crate::router_call_contract::error::GenericError;

// fallback_headers_adopted and the source are B312's to change; the readers below only see what the source reports.
pub struct MessagesStream {
    pub source: Box<dyn GenericStream>,
    pub hidden_params: HiddenParams,
    pub fallback_headers_adopted: bool,
}

impl MessagesStream {
    // FallbackAwareAnthropicMessagesStream.__init__: the source, the hidden params copied from it, and the flag off.
    #[must_use]
    pub fn new(source: Box<dyn GenericStream>) -> Self {
        let hidden_params = source.hidden_params();
        Self {
            source,
            hidden_params,
            fallback_headers_adopted: false,
        }
    }
}

#[async_trait]
impl GenericStream for MessagesStream {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, GenericError> {
        self.source.next_chunk().await
    }

    async fn close(&mut self) {
        self.source.close().await;
    }

    fn hidden_params(&self) -> HiddenParams {
        self.hidden_params.clone()
    }

    fn has_buffered_provider_output(&self) -> bool {
        self.source.has_buffered_provider_output()
    }

    fn chunks(&self) -> Option<Vec<Json>> {
        self.source.chunks()
    }

    fn messages(&self) -> Option<Vec<Json>> {
        self.source.messages()
    }

    fn model(&self) -> Option<String> {
        self.source.model()
    }
}
