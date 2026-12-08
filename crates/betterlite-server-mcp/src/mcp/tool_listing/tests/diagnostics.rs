#![cfg(test)]
use super::super::{diagnostics::log_failure, error::Failure};
use betterlite_mcp::client::cleanup::http_client::ResponseHead;
use betterlite_mcp::client::http_transport::capture::{CaptureRecord, Exchange};
use betterlite_mcp::client::http_transport::error::McpHttpError;
use betterlite_mcp::client::sdk_transport::error::SdkError;
use betterlite_mcp::client::sessions::error::SessionError;
use betterlite_mcp::client::sessions::stream::StreamFailure;
use betterlite_redact::secret::Redactor;
use bytes::Bytes;
use http::{HeaderMap, Method};
use rstest::rstest;
use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tracing::Level;
use tracing::subscriber::with_default;
use tracing_subscriber::fmt::MakeWriter;
use url::Url;

#[derive(Clone, Default)]
struct Writer(Arc<Mutex<Vec<u8>>>);
impl Write for Writer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl<'writer> MakeWriter<'writer> for Writer {
    type Writer = Self;
    fn make_writer(&'writer self) -> Self {
        self.clone()
    }
}

#[rstest]
#[case::runtime(false)]
#[case::stream(true)]
fn logs_upstream_preview(#[case] stream: bool) {
    let head = ResponseHead {
        status: 503,
        headers: HeaderMap::new(),
        capture: Some(CaptureRecord {
            exchange: Exchange {
                method: Method::POST,
                url: Url::parse("https://upstream.test/mcp").unwrap(),
                request_headers: HeaderMap::new(),
                request_body: Bytes::new(),
                status: 503,
                response_headers: HeaderMap::new(),
            },
            preview: "captured safe preview".to_owned(),
        }),
    };
    let sdk = Arc::new(SdkError::Http(Arc::new(McpHttpError::Status(Box::new(
        head,
    )))));
    let error = Failure::Session(if stream {
        SessionError::Stream(Arc::new(StreamFailure::Http(sdk)))
    } else {
        SessionError::Runtime(sdk)
    });
    let writer = Writer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(Level::WARN)
        .with_writer(writer.clone())
        .finish();
    with_default(subscriber, || {
        log_failure(&error, "native", &Redactor::new(16).unwrap());
    });
    let bytes = writer.0.lock().unwrap().clone();
    let message = String::from_utf8(bytes).unwrap();
    assert!(message.contains("Failed to get tools from server native:"));
    assert!(message.contains("upstream exchange:"));
    assert!(message.contains("503"));
    assert!(message.contains("captured safe preview"));
    assert!(message.contains("POST"));
    assert!(message.contains("POST https://upstream.test/ -> HTTP 503"));
    assert!(!message.contains("/mcp"));
}
