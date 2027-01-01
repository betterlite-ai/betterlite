use std::collections::BTreeMap;
use std::future::ready;
use std::mem::take;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::request_body::{
    JsonObject, ParsedJson, RequestBodyError, parse_json_bytes,
};
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_transcribe::live::ProbeError;
use betterlite_transcribe::live::signing::AwsSigner;
use betterlite_transcribe::records::{
    GetTranscriptionJobRequest, JobLookup, JobLookupFuture, TranscribeRefusal,
    TranscriptionJobRecord, TranscriptionJobResponse, TranscriptionJobTag,
};
use rust_decimal::Decimal;
use serde::Deserialize;
use tower::ServiceExt as _;

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::pass_through_logging::transcribe_logging::TranscribeRates;
use crate::passthrough_openai_routes::ports::RouteCall;
use crate::passthrough_openai_routes::tests::testing::credentials;
use crate::passthrough_speech_routes::ports::{
    JobLookups, SpeechBodies, SpeechBodyError, SpeechForward, SpeechRelay, SpeechSettings,
    TRANSCRIBE_MEDIA_BUCKETS,
};
use crate::passthrough_speech_routes::{SpeechRouteDeps, router};

pub(super) const AZURE_ENV: &[(&str, &str)] = &[
    ("AZURE_SPEECH_REGION", "westus"),
    ("AZURE_SPEECH_API_KEY", "azure-key"),
];
pub(super) const AWS_ENV: &[(&str, &str)] = &[("AWS_REGION_NAME", "us-west-2")];
pub(super) const MEDIA_SETTINGS: &str = r#"{"transcribe_media_buckets":["media-bucket"]}"#;
pub(super) const OWNER: &str = "key:hashed-key";
pub(super) const START_BODY: &str = r#"{"TranscriptionJobName":"job-1","Media":{"MediaFileUri":"s3://media-bucket/a.wav"},"LanguageCode":"en-US"}"#;
pub(super) const SIGNATURE: &str = "AWS4-HMAC-SHA256 Signature=test";

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Clone)]
pub(super) struct Relayed {
    pub(super) endpoint: String,
    pub(super) target: String,
    pub(super) headers: HeaderMap,
    pub(super) streaming: bool,
    pub(super) provider: Option<String>,
    pub(super) custom_body: Option<JsonObject>,
    pub(super) raw_body: Bytes,
}

#[derive(Default)]
pub(super) struct RelayFake(Mutex<Vec<Relayed>>);

impl RelayFake {
    pub(super) fn calls(&self) -> Vec<Relayed> {
        lock(&self.0).clone()
    }
}

#[async_trait]
impl SpeechRelay for RelayFake {
    async fn relay(&self, forward: SpeechForward, _call: RouteCall<'_>) -> Response {
        lock(&self.0).push(Relayed {
            endpoint: forward.params.endpoint,
            target: forward.params.target,
            headers: forward.params.custom_headers,
            streaming: forward.params.is_streaming_request,
            provider: forward.params.custom_llm_provider,
            custom_body: forward.custom_body,
            raw_body: forward.raw_body,
        });
        (StatusCode::CREATED, "relayed").into_response()
    }
}

#[derive(Default)]
pub(super) struct BodiesFake(Mutex<Vec<&'static str>>);

impl BodiesFake {
    pub(super) fn reads(&self) -> Vec<&'static str> {
        lock(&self.0).clone()
    }
}

#[async_trait]
impl SpeechBodies for BodiesFake {
    async fn raw_body(&self, request: &mut Request) -> Result<Bytes, SpeechBodyError> {
        lock(&self.0).push("raw");
        let body = take(request.body_mut());
        to_bytes(body, usize::MAX)
            .await
            .map_err(SpeechBodyError::Unreadable)
    }

    async fn json_body(&self, request: &mut Request) -> Result<JsonObject, SpeechBodyError> {
        lock(&self.0).push("json");
        let body = take(request.body_mut());
        let bytes = to_bytes(body, usize::MAX)
            .await
            .map_err(SpeechBodyError::Unreadable)?;
        match parse_json_bytes(&bytes) {
            ParsedJson::Object(object) => Ok(object),
            ParsedJson::NotObject => Err(SpeechBodyError::Json(RequestBodyError::NotAnObject)),
            ParsedJson::Invalid => Err(SpeechBodyError::Json(RequestBodyError::InvalidJson)),
        }
    }
}

#[derive(Clone)]
pub(super) struct Signing {
    pub(super) region: String,
    pub(super) url: String,
    pub(super) body: String,
    pub(super) headers: Vec<(String, String)>,
}

pub(super) struct SignerFake {
    calls: Mutex<Vec<Signing>>,
    fails: bool,
}

impl SignerFake {
    pub(super) fn calls(&self) -> Vec<Signing> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl AwsSigner for SignerFake {
    async fn sign_json_post(
        &self,
        region: &str,
        url: &str,
        body: &str,
        headers: &[(String, String)],
    ) -> Result<AwsSignedRequest, ProbeError> {
        lock(&self.calls).push(Signing {
            region: region.to_owned(),
            url: url.to_owned(),
            body: body.to_owned(),
            headers: headers.to_vec(),
        });
        if self.fails {
            return Err(ProbeError::TaskClosed);
        }
        Ok(AwsSignedRequest {
            method: "POST".to_owned(),
            url: format!("{url}?signed"),
            headers: vec![
                ("authorization".to_owned(), SIGNATURE.to_owned()),
                ("x-amz-date".to_owned(), "20261224T000000Z".to_owned()),
            ],
            body: format!("signed:{body}").into_bytes(),
        })
    }

    async fn sign_s3_get(&self, _region: &str, _url: &str) -> Result<AwsSignedRequest, ProbeError> {
        Err(ProbeError::TaskClosed)
    }
}

pub(super) struct LookupsFake {
    owner: Option<String>,
    asked: Arc<Mutex<Vec<(String, String)>>>,
}

impl LookupsFake {
    pub(super) fn asked(&self) -> Vec<(String, String)> {
        lock(&self.asked).clone()
    }
}

impl JobLookups for LookupsFake {
    fn job_lookup(&self, region: &str) -> Box<dyn JobLookup> {
        Box::new(JobFake {
            region: region.to_owned(),
            owner: self.owner.clone(),
            asked: Arc::clone(&self.asked),
        })
    }
}

struct JobFake {
    region: String,
    owner: Option<String>,
    asked: Arc<Mutex<Vec<(String, String)>>>,
}

impl JobLookup for JobFake {
    fn get_transcription_job<'lookup>(
        &'lookup self,
        request: &'lookup GetTranscriptionJobRequest,
    ) -> JobLookupFuture<'lookup> {
        let name = request.transcription_job_name.clone();
        lock(&self.asked).push((self.region.clone(), name));
        let tags = self
            .owner
            .iter()
            .map(|owner| TranscriptionJobTag {
                key: Some("litellm-owner".to_owned()),
                value: Some(owner.clone()),
            })
            .collect();
        let job = TranscriptionJobRecord {
            transcription_job_status: None,
            creation_time: None,
            media: None,
            tags,
        };
        Box::pin(ready(Ok(TranscriptionJobResponse {
            transcription_job: Some(job),
        })))
    }
}

struct RatesFake(Option<Decimal>);

impl TranscribeRates for RatesFake {
    fn cost_per_second(&self) -> Option<Decimal> {
        self.0
    }
}

#[derive(Clone, Copy)]
pub(super) struct Options {
    pub(super) rate: Option<Decimal>,
    pub(super) settings: &'static str,
    pub(super) owner: Option<&'static str>,
    pub(super) signer_fails: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            rate: Some(Decimal::new(24, 5)),
            settings: MEDIA_SETTINGS,
            owner: Some(OWNER),
            signer_fails: false,
        }
    }
}

pub(super) struct SettingsFake(Option<JsonValue>);

impl SpeechSettings for SettingsFake {
    fn transcribe_media_buckets(&self) -> Option<JsonValue> {
        self.0.clone()
    }
}

pub(super) struct Harness {
    pub(super) relay: Arc<RelayFake>,
    pub(super) bodies: Arc<BodiesFake>,
    pub(super) signer: Arc<SignerFake>,
    pub(super) lookups: Arc<LookupsFake>,
    pub(super) router: Router,
}

pub(super) fn harness(environment: &[(&str, &str)]) -> Harness {
    harness_over(credentials(environment), Options::default())
}

pub(super) fn harness_over(credentials: PassthroughEndpointRouter, options: Options) -> Harness {
    let relay = Arc::new(RelayFake::default());
    let bodies = Arc::new(BodiesFake::default());
    let signer = Arc::new(SignerFake {
        calls: Mutex::new(Vec::new()),
        fails: options.signer_fails,
    });
    let lookups = Arc::new(LookupsFake {
        owner: options.owner.map(str::to_owned),
        asked: Arc::new(Mutex::new(Vec::new())),
    });
    let relay_handle = Arc::clone(&relay);
    let relay_port: Arc<dyn SpeechRelay> = relay_handle;
    let bodies_handle = Arc::clone(&bodies);
    let bodies_port: Arc<dyn SpeechBodies> = bodies_handle;
    let signer_handle = Arc::clone(&signer);
    let signer_port: Arc<dyn AwsSigner> = signer_handle;
    let lookups_handle = Arc::clone(&lookups);
    let lookups_port: Arc<dyn JobLookups> = lookups_handle;
    let mut stored: BTreeMap<String, JsonValue> =
        serde_json::from_str(options.settings).expect("the settings parse");
    let deps = SpeechRouteDeps {
        relay: relay_port,
        bodies: bodies_port,
        secrets: Arc::new(SharedEndpointRouter::from(credentials)),
        signer: signer_port,
        lookups: lookups_port,
        rates: Arc::new(RatesFake(options.rate)),
        settings: Arc::new(SettingsFake(stored.remove(TRANSCRIBE_MEDIA_BUCKETS))),
    };
    Harness {
        relay,
        bodies,
        signer,
        lookups,
        router: router(deps),
    }
}

pub(super) fn request(method: &str, uri: &str, body: &str, caller: AuthContext) -> Request {
    let mut built = Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::from(body.to_owned()))
        .expect("the test request builds");
    built.extensions_mut().insert(caller);
    built
}

pub(super) struct Answer {
    pub(super) status: StatusCode,
    pub(super) detail: Option<String>,
}

#[derive(Deserialize)]
struct DetailText {
    detail: String,
}

impl Answer {
    pub(super) fn refusal(&self) -> TranscribeRefusal {
        TranscribeRefusal {
            status_code: self.status.as_u16(),
            detail: self.detail.clone().unwrap_or_default(),
        }
    }
}

pub(super) fn refusal(status_code: u16, detail: &str) -> TranscribeRefusal {
    TranscribeRefusal {
        status_code,
        detail: detail.to_owned(),
    }
}

pub(super) async fn send(harness: &Harness, request: Request) -> Answer {
    let router = harness.router.clone();
    let response = router.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    let detail = serde_json::from_slice::<DetailText>(&bytes)
        .ok()
        .map(|body| body.detail);
    Answer { status, detail }
}

pub(super) fn member() -> AuthContext {
    caller_through_key_stage("{}")
}

pub(super) fn header_pairs(headers: &HeaderMap) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(name, value)| (name.as_str(), value.to_str().expect("the header is text")))
        .collect()
}

pub(super) fn json(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the test body parses")
}
