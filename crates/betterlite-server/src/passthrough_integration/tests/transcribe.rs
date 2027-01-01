use std::pin::pin;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::Response;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_transcribe::policy::eligibility::unpriceable_request_reason;
use betterlite_transcribe::records::GetTranscriptionJobRequest;
use futures_util::FutureExt as _;
use rust_decimal::Decimal;

use super::{App, Charge, success_body};
use crate::app::pass_through::routes::deps::PassThroughState;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::management_effects::wrapper::default_management_auth;
use crate::pass_through_logging::transcribe_logging::{
    TRANSCRIBE_PRICED_OPERATION, TranscribeRates as _,
};
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_helpers::routes::PassThroughRoutes as _;
use crate::passthrough_saas_routes::forward::route_params;

const JOB: &str = r#"{"TranscriptionJobName":"job-b102","MediaFormat":"wav","Media":{"MediaFileUri":"s3://example/input.wav"}}"#;
const START: &str = "Transcribe.StartTranscriptionJob";
const AWS: &str = "transcribe.us-east-1.amazonaws.com";
const PRICE: &[u8] = br#"{"transcribe/StartTranscriptionJob":{"mode":"audio_transcription","litellm_provider":"transcribe","input_cost_per_second":0.0002,"output_cost_per_second":0}}"#;

fn publish(store: &CatalogStore, bytes: &[u8]) {
    let snapshot = CatalogSnapshot {
        catalog: Arc::new(ModelCatalog::parse(bytes, UnknownFields::Reject).unwrap()),
        cost_map: Arc::new(ModelCostMap::parse(bytes).unwrap()),
        provenance: CatalogProvenance::default(),
    };
    store.store(Arc::new(snapshot));
}

fn admission(app: &App) {
    let runtime = shared_runtime(&app.state).unwrap();
    let rates = &runtime.speech_rates;
    let store = &app.state.shared.model_cost;
    publish(store, b"{}");
    let missing =
        unpriceable_request_reason(TRANSCRIBE_PRICED_OPERATION, JOB, rates.cost_per_second());
    assert!(missing.unwrap().contains("input_cost_per_second"));
    publish(store, PRICE);
    let price = rates.cost_per_second();
    assert_eq!(price, Some(Decimal::new(2, 4)));
    assert_eq!(
        unpriceable_request_reason(TRANSCRIBE_PRICED_OPERATION, JOB, price),
        None
    );
}

// Enter the production relay at the speech handler's handoff, with its operation and provider.
async fn start(app: &App) {
    let state = PassThroughState::new(&app.state).unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("x-amz-target", HeaderValue::from_static(START));
    let route = route_params(
        TRANSCRIBE_PRICED_OPERATION.to_owned(),
        format!("https://{AWS}/"),
        headers,
        Some("transcribe"),
        None,
    );
    let mut request = Request::post("/transcribe/StartTranscriptionJob")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(JOB))
        .unwrap();
    let auth = default_management_auth(None).unwrap();
    let call = EndpointCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        auth: &auth,
        subpath: None,
    };
    let response = state.routes.call_route(route, call).await.unwrap();
    let _body = success_body(response).await;
}

pub(super) async fn billing(app: &mut App) {
    admission(app);
    let started = r#"{"TranscriptionJob":{"TranscriptionJobStatus":"IN_PROGRESS"}}"#;
    app.upstream
        .reply(StatusCode::OK, "application/json", Body::from(started));
    let pending = app.upstream.delayed("application/json");
    start(app).await;
    let first = app.upstream.requests.try_recv().unwrap();
    assert_eq!(first.host, AWS);
    assert_eq!(first.target.as_deref(), Some(START));
    let poll = app.upstream.requests.recv().await.unwrap();
    assert_eq!(poll.host, AWS);
    assert_eq!(
        poll.target.as_deref(),
        Some("Transcribe.GetTranscriptionJob")
    );
    let lookup: GetTranscriptionJobRequest = serde_json::from_slice(&poll.body).unwrap();
    assert_eq!(lookup.transcription_job_name, "job-b102");
    assert!(app.recorder.successes.lock().unwrap().is_empty());
    // With no media in the completed job the logger must charge the 28,800 second cap at the new rate.
    let expected = [Charge {
        prompt: 0,
        completion: 0,
        total: 0,
        cost: Decimal::new(576, 2),
    }];
    app.tasks.close();
    app.tasks.wait().await;
    let runtime = Arc::clone(app.runtime());
    let mut drain = pin!(app.shutdown(&expected));
    assert!(drain.as_mut().now_or_never().is_none());
    assert!(runtime.tasks.is_closed());
    assert!(!runtime.tasks.is_empty());
    pending
        .try_send(r#"{"TranscriptionJob":{"TranscriptionJobStatus":"COMPLETED"}}"#)
        .unwrap();
    drop(pending);
    drain.await;
}
