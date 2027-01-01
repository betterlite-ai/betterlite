use std::future::poll_fn;
use std::pin::pin;
use std::str::from_utf8;
use std::sync::Arc;
use std::task::Poll;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::model_metadata_resolution::names::ModelCostMap;
use betterlite_models::source::{CatalogProvenance, CatalogSnapshot, CatalogStore};
use betterlite_transcribe::records::GetTranscriptionJobRequest;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use super::{AUTH, App, Charge, success_body};

const ROUTE: &str = "/transcribe/StartTranscriptionJob";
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

async fn admission(app: &App) {
    publish(&app.state.shared.model_cost, b"{}");
    let request = Request::post(ROUTE)
        .header(header::AUTHORIZATION, AUTH)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(JOB))
        .unwrap();
    let rejected = app.router.clone().oneshot(request).await.unwrap();
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    let detail = to_bytes(rejected.into_body(), 4096).await.unwrap();
    let message = from_utf8(&detail).unwrap();
    assert!(message.contains("input_cost_per_second"), "{message}");
    assert!(app.upstream.requests.is_empty());
    publish(&app.state.shared.model_cost, PRICE);
}

async fn verify_job(app: &mut App) {
    let first = app.upstream.requests.try_recv().unwrap();
    assert_eq!(first.host, AWS);
    assert_eq!(first.target.as_deref(), Some(START));
    let job: GetTranscriptionJobRequest = serde_json::from_slice(&first.body).unwrap();
    assert_eq!(job.transcription_job_name, "job-b102");
    let poll = app.upstream.requests.recv().await.unwrap();
    assert_eq!(poll.host, AWS);
    assert_eq!(
        poll.target.as_deref(),
        Some("Transcribe.GetTranscriptionJob")
    );
    let lookup: GetTranscriptionJobRequest = serde_json::from_slice(&poll.body).unwrap();
    assert_eq!(lookup, job);
}

pub(super) async fn billing(app: &mut App) {
    admission(app).await;
    let runtime = Arc::clone(app.runtime());
    let started = r#"{"TranscriptionJob":{"TranscriptionJobStatus":"IN_PROGRESS"}}"#;
    app.upstream
        .reply(StatusCode::OK, "application/json", Body::from(started));
    let pending = app.upstream.delayed("application/json");
    let body = success_body(app.post(ROUTE, JOB).await).await;
    assert_eq!(body.as_ref(), started.as_bytes());
    assert!(Arc::ptr_eq(&runtime, app.runtime()));
    verify_job(app).await;
    assert!(app.recorder.successes.lock().unwrap().is_empty());
    // With no media in the completed job the logger must charge the 28,800 second cap at the new rate.
    let expected = [Charge {
        prompt: 0,
        completion: 0,
        total: 0,
        cost: Decimal::new(576, 2),
    }];
    let mut drain = pin!(app.shutdown(&expected));
    poll_fn(|context| {
        assert!(drain.as_mut().poll(context).is_pending());
        if runtime.tasks.is_closed() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    })
    .await;
    assert!(runtime.workers_stopped.get().is_some());
    assert!(!runtime.tasks.is_empty());
    pending
        .try_send(r#"{"TranscriptionJob":{"TranscriptionJobStatus":"COMPLETED"}}"#)
        .unwrap();
    drop(pending);
    drain.await;
}
