#![cfg(test)]

use std::future::{Future, ready};
use std::mem;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::api::image_contracts::records::{ImageFile, ImageParams, ImageResponse};
use betterlite_openai::image_variations::transport::ImageVariationTransport;
use http::{HeaderMap, Method};
use rstest::rstest;
use secrecy::SecretString;
use uuid::Uuid;

use super::TopazVariations;
use crate::api::image_variations::error::ImageVariationError;
use crate::api::image_variations::topaz::{TopazVariationExecutor as _, TopazVariationRequest};

const CREATED: i64 = 1_700_000_000;

// None answers TransportError::Closed, the one transport failure a test can build
struct Recording {
    sent: Mutex<Vec<OutboundRequest>>,
    answer: Option<(u16, Vec<u8>)>,
}

impl Recording {
    fn answering(status: u16, body: &[u8]) -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            answer: Some((status, body.to_vec())),
        }
    }

    const fn closed() -> Self {
        Self {
            sent: Mutex::new(Vec::new()),
            answer: None,
        }
    }

    fn take(&self) -> Vec<OutboundRequest> {
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        mem::take(&mut *sent)
    }
}

impl ImageVariationTransport for Recording {
    fn create_variation(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        self.sent
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        let answer = match &self.answer {
            Some((status, body)) => Ok(UpstreamResponse {
                status: *status,
                headers: HeaderMap::new(),
                body: body.clone(),
            }),
            None => Err(TransportError::Closed),
        };
        ready(answer)
    }
}

const fn identify() -> Uuid {
    Uuid::nil()
}

const fn clock() -> i64 {
    CREATED
}

fn request(async_call: bool, optional_params: ImageParams) -> TopazVariationRequest {
    TopazVariationRequest {
        model: "Standard V2".to_owned(),
        image: ImageFile {
            filename: Some("cat.jpg".to_owned()),
            content: b"jpeg bytes".to_vec(),
            content_type: Some("image/jpeg".to_owned()),
        },
        optional_params,
        api_key: SecretString::from("topaz-key"),
        api_base: "http://topaz.test".to_owned(),
        timeout_seconds: 30.0,
        async_call,
        metadata: ImageParams::new(),
    }
}

async fn answered(
    transport: &Recording,
    call: TopazVariationRequest,
) -> Result<ImageResponse, ImageVariationError> {
    let executor = TopazVariations {
        transport,
        identify,
        clock,
    };
    let Some(pending) = executor.execute(call)? else {
        panic!("the Topaz executor always answers a pending call");
    };
    pending.await
}

#[rstest]
#[case::sync_post_takes_the_call_timeout(false, Duration::from_secs(30))]
#[case::async_post_takes_the_session_timeout(true, Duration::from_secs(300))]
#[tokio::test]
async fn media_providers_topaz_posts_the_image_to_the_enhance_url(
    #[case] async_call: bool,
    #[case] deadline: Duration,
) {
    let transport = Recording::answering(200, b"enhanced");
    let response = answered(&transport, request(async_call, ImageParams::new()))
        .await
        .unwrap();
    assert_eq!(response.created, CREATED);
    let data = response.data.unwrap();
    assert_eq!(data.len(), 1);
    assert_eq!(data[0].b64_json.as_deref(), Some("ZW5oYW5jZWQ="));
    assert_eq!(data[0].url, None);
    let sent = transport.take();
    let [posted] = sent.as_slice() else {
        panic!("one request, got {}", sent.len());
    };
    assert_eq!(posted.method, Method::POST);
    assert_eq!(posted.url.as_str(), "http://topaz.test/image/v1/enhance");
    assert_eq!(posted.headers.len(), 2);
    assert_eq!(posted.headers["x-api-key"], "topaz-key");
    assert_eq!(posted.headers["accept"], "image/jpeg");
    assert_eq!(posted.deadline, deadline);
    let RequestBody::Multipart { boundary, parts } = &posted.body else {
        panic!("a multipart body, got {:?}", posted.body);
    };
    assert_eq!(boundary, &Uuid::nil().simple().to_string());
    let [image] = parts.as_slice() else {
        panic!("one image part, got {parts:?}");
    };
    assert_eq!(image.name, "image");
    assert_eq!(image.file_name.as_deref(), Some("cat.jpg"));
    assert_eq!(image.content_type.as_deref(), Some("image/jpeg"));
    assert_eq!(image.data, b"jpeg bytes");
}

#[rstest]
#[case::httpx_writes_data_before_files(false, ["output_format", "image"])]
#[case::aiohttp_keeps_files_first(true, ["image", "output_format"])]
#[tokio::test]
async fn media_providers_topaz_orders_the_form_as_its_client_does(
    #[case] async_call: bool,
    #[case] names: [&str; 2],
) {
    let transport = Recording::answering(200, b"enhanced");
    let mut params = ImageParams::new();
    params.insert("output_format".to_owned(), Json::Text("jpeg".to_owned()));
    answered(&transport, request(async_call, params))
        .await
        .unwrap();
    let sent = transport.take();
    let RequestBody::Multipart { parts, .. } = &sent[0].body else {
        panic!("a multipart body");
    };
    let posted: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
    assert_eq!(posted, names);
    let field = parts.iter().find(|part| part.file_name.is_none()).unwrap();
    assert_eq!(field.data, b"jpeg");
}

#[rstest]
#[case::httpx_keeps_the_status_and_body(false, 401, "bad key")]
#[case::aiohttp_answers_the_reason_as_a_500(true, 500, "Unauthorized")]
#[tokio::test]
async fn media_providers_topaz_failed_status_raises_its_client_s_exception(
    #[case] async_call: bool,
    #[case] status: u16,
    #[case] message: &str,
) {
    let transport = Recording::answering(401, b"bad key");
    let failure = answered(&transport, request(async_call, ImageParams::new()))
        .await
        .unwrap_err();
    let ImageVariationError::Topaz(raised) = failure else {
        panic!("a Topaz failure, got {failure}");
    };
    assert_eq!(raised.status_code, Some(status));
    assert_eq!(raised.message, message);
}

#[tokio::test]
async fn media_providers_topaz_unreachable_host_is_a_500_with_the_client_text() {
    let transport = Recording::closed();
    let failure = answered(&transport, request(false, ImageParams::new()))
        .await
        .unwrap_err();
    let ImageVariationError::Topaz(raised) = failure else {
        panic!("a Topaz failure, got {failure}");
    };
    assert_eq!(raised.status_code, Some(500));
    assert_eq!(raised.message, TransportError::Closed.to_string());
}

#[tokio::test]
async fn media_providers_topaz_negative_timeout_is_refused_before_the_post() {
    let transport = Recording::answering(200, b"enhanced");
    let mut call = request(false, ImageParams::new());
    call.timeout_seconds = -1.0;
    let failure = answered(&transport, call).await.unwrap_err();
    assert!(
        matches!(failure, ImageVariationError::InvalidTimeout { .. }),
        "{failure}"
    );
    assert!(transport.take().is_empty());
}
