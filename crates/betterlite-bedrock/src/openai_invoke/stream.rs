use crate::reasoning_stream::stream::StreamingHandler;

pub struct StreamInput<Stream> {
    pub stream: Stream,
    pub sync_stream: bool,
    pub json_mode: Option<bool>,
}

pub struct ResponseStream<Stream> {
    pub input: StreamInput<Stream>,
    pub handler: StreamingHandler,
}

impl<Stream> From<StreamInput<Stream>> for ResponseStream<Stream> {
    fn from(input: StreamInput<Stream>) -> Self {
        Self {
            input,
            handler: StreamingHandler::default(),
        }
    }
}
