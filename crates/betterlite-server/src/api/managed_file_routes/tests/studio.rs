#![cfg(test)]

use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use futures_util::future::{Either, select};
use jiff::tz::TimeZone;
use std::convert::Infallible;
use std::future;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::IntoResponse as _;
use betterlite_core::api::file_provider_read::target::ReadOperation;
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_prompts::media_metadata::{FileBody, FileData};
use betterlite_provider::studio_dispatch::files::StudioFiles;
use betterlite_vertex::studio_files::RequestParams;
use futures_util::stream;
use rstest::rstest;
use secrecy::SecretString;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::{answer_of, delete, family, gateway};

const META: &str = r#"{"uri":"files/f","displayName":"note.txt","sizeBytes":"3","createTime":"2026-03-01T10:00:00.000Z"}"#;

fn file() -> FileData {
    FileData::Tuple3 {
        filename: Some("note.txt".to_owned()),
        content: FileBody::Bytes(b"abc".to_vec()),
        content_type: Some("text/plain".to_owned()),
    }
}

fn params(base: String) -> RequestParams {
    RequestParams {
        api_base: Some(base),
        api_key: Some(SecretString::from("studio-key")),
    }
}

type Requests = mpsc::Receiver<(String, HeaderMap, Bytes, Method)>;

async fn studio_mock(status: StatusCode, location: bool) -> (String, Requests, JoinSet<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let session = format!("{base}/bytes?id=7");
    let (record, received) = mpsc::channel(8);
    let app = Router::new().fallback(
        move |method: Method, uri: Uri, headers: HeaderMap, bytes: Bytes| {
            let session_url = session.clone();
            let log = record.clone();
            async move {
                let path = uri.to_string();
                log.send((path.clone(), headers, bytes, method.clone()))
                    .await
                    .unwrap();
                match path.as_str() {
                    "/upload/v1beta/files" if location => {
                        (status, [("x-goog-upload-url", session_url)]).into_response()
                    }
                    "/upload/v1beta/files" => status.into_response(),
                    "/bytes?id=7" => format!(r#"{{"file":{META}}}"#).into_response(),
                    "/v1beta/files/f" if status == StatusCode::NOT_FOUND => (
                        status,
                        r#"{"error":{"type":"other","param":"file_id","message":"missing"}}"#,
                    )
                        .into_response(),
                    "/v1beta/files/f" if method == Method::DELETE => (status, "{}").into_response(),
                    "/v1beta/files/f" => META.into_response(),
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        },
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, received, tasks)
}

#[rstest]
#[case::ok(StatusCode::OK, true, 200)]
#[case::no_url(StatusCode::OK, false, 500)]
#[case::bad_start(StatusCode::BAD_REQUEST, true, 400)]
#[tokio::test]
async fn studio_resumable(
    #[case] status: StatusCode,
    #[case] location: bool,
    #[case] expected: u16,
) {
    let (state, _) = gateway("");
    let (base, mut received, _tasks) = studio_mock(status, location).await;
    let local = LocalTimeContext {
        zone: TimeZone::UTC,
    };
    let client = StudioFiles {
        client: &state.shared.client,
        settings: &state.config.sections.studio_identity,
        timeout: FineTuningTimeout::Seconds(10.0),
    };
    let args = params(base);
    let result = client.upload(&file(), &args, 0, &local).await;
    let (start, headers, body, start_method) = received.try_recv().unwrap();
    assert_eq!(start_method, Method::POST);
    assert_eq!(start, "/upload/v1beta/files");
    assert_eq!(headers.get("x-goog-api-key").unwrap(), "studio-key");
    assert_eq!(headers.get("x-goog-upload-command").unwrap(), "start");
    assert_eq!(
        headers.get("x-goog-upload-header-content-length").unwrap(),
        "3"
    );
    assert_eq!(
        headers.get("x-goog-upload-header-content-type").unwrap(),
        "text/plain"
    );
    assert_eq!(body, r#"{"file":{"display_name":"note.txt"}}"#);
    if expected != 200 {
        assert_eq!(result.unwrap_err().status(), expected);
        assert!(received.try_recv().is_err());
        return;
    }
    assert_eq!(result.unwrap().id, "files/f");
    let (url, finish, data, finish_method) = received.try_recv().unwrap();
    assert_eq!(finish_method, Method::POST);
    assert_eq!(url, "/bytes?id=7");
    assert_eq!(
        finish.get("x-goog-upload-command").unwrap(),
        "upload, finalize"
    );
    assert_eq!(finish.get("x-goog-upload-offset").unwrap(), "0");
    assert!(!finish.contains_key("x-goog-api-key"));
    assert_eq!(data, "abc");
    let read = client
        .read(
            ReadOperation::Retrieve { file_id: "files/f" },
            &args,
            &local,
        )
        .await
        .unwrap();
    assert_eq!(read.id, "files/f");
    assert_eq!(received.try_recv().unwrap().0, "/v1beta/files/f");
    assert_eq!(client.delete("files/f", &args).await.unwrap().id, "files/f");
    assert_eq!(received.try_recv().unwrap().0, "/v1beta/files/f");
    client
        .read(ReadOperation::List { purpose: None }, &args, &local)
        .await
        .unwrap_err();
    assert!(received.try_recv().is_err());
}

#[rstest]
#[case::success(StatusCode::OK, true, StatusCode::OK)]
#[case::failed_start(StatusCode::BAD_REQUEST, true, StatusCode::BAD_REQUEST)]
#[case::missing_session(StatusCode::OK, false, StatusCode::INTERNAL_SERVER_ERROR)]
#[tokio::test]
async fn studio_file_routes(
    #[case] status: StatusCode,
    #[case] location: bool,
    #[case] expected: StatusCode,
) {
    let (base, mut requests, _tasks) = studio_mock(status, location).await;
    let app = family::file_app("gemini", "gemini/gemini-2.5-flash", &base);
    let request = family::upload("gemini", "assistants");
    let (created, record) = answer_of(app.clone().oneshot(request).await.unwrap()).await;
    let (path, headers, _, start) = requests.try_recv().unwrap();
    assert_eq!(start, Method::POST);
    assert_eq!(path, "/upload/v1beta/files");
    assert_eq!(headers.get("x-goog-upload-command").unwrap(), "start");
    assert_eq!(
        headers.get("x-goog-upload-header-content-length").unwrap(),
        "5"
    );
    assert_eq!(created, expected, "{record}");
    if expected != StatusCode::OK {
        assert!(requests.try_recv().is_err());
        return;
    }
    assert_eq!(record.get("id").unwrap(), "files/f");
    let (url, sent, body, finalize) = requests.try_recv().unwrap();
    assert_eq!(finalize, Method::POST);
    assert_eq!(url, "/bytes?id=7");
    assert_eq!(
        sent.get("x-goog-upload-command").unwrap(),
        "upload, finalize"
    );
    assert_eq!(body, "hello");
    let metadata = family::get("/gemini/v1/files/files/f");
    let (read, item) = answer_of(app.clone().oneshot(metadata).await.unwrap()).await;
    assert_eq!(read, StatusCode::OK, "{item}");
    assert_eq!(item.get("id").unwrap(), "files/f");
    let (target, _, _, retrieve) = requests.try_recv().unwrap();
    assert_eq!(retrieve, Method::GET);
    assert_eq!(target, "/v1beta/files/f");
    let removal = delete("/v1/files/files/f?custom_llm_provider=gemini");
    let (removed, result) = answer_of(app.oneshot(removal).await.unwrap()).await;
    assert_eq!(removed, StatusCode::OK, "{result}");
    assert_eq!(result.get("id").unwrap(), "files/f");
    let (resource, _, _, method) = requests.try_recv().unwrap();
    assert_eq!(method, Method::DELETE);
    assert_eq!(resource, "/v1beta/files/f");
    assert!(requests.try_recv().is_err());
}

#[rstest]
#[case::provider(false)]
#[case::proxy(true)]
#[tokio::test]
async fn cancellation_closes_start_response(#[case] through_route: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (signal, mut started) = mpsc::channel(1);
    let app = Router::new().fallback(move || {
        let ready = signal.clone();
        async move {
            let (active, closed) = oneshot::channel::<()>();
            Body::from_stream(stream::once(async move {
                ready.send(closed).await.unwrap();
                let _active = active;
                future::pending::<Result<Bytes, Infallible>>().await
            }))
        }
    });
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut upload = Box::pin(async {
        if through_route {
            let proxy = family::file_app("gemini", "gemini/gemini-2.5-flash", &base);
            let _response = proxy
                .oneshot(family::upload("gemini", "assistants"))
                .await
                .unwrap();
        } else {
            let (state, _) = gateway("");
            let local = LocalTimeContext {
                zone: TimeZone::UTC,
            };
            let client = StudioFiles {
                client: &state.shared.client,
                settings: &state.config.sections.studio_identity,
                timeout: FineTuningTimeout::Seconds(10.0),
            };
            let _file = client
                .upload(&file(), &params(base), 0, &local)
                .await
                .unwrap();
        }
    });
    let closed = match select(upload.as_mut(), Box::pin(started.recv())).await {
        Either::Right((Some(wait), _)) => wait,
        Either::Right((None, _)) | Either::Left(_) => {
            panic!("the upload must wait for the active response")
        }
    };
    drop(upload);
    timeout(Duration::from_secs(5), closed)
        .await
        .unwrap()
        .unwrap_err();
}

#[rstest]
#[case::unexpected_success(StatusCode::NO_CONTENT, StatusCode::INTERNAL_SERVER_ERROR)]
#[case::missing(StatusCode::NOT_FOUND, StatusCode::NOT_FOUND)]
#[tokio::test]
async fn studio_delete_failure(#[case] upstream: StatusCode, #[case] expected: StatusCode) {
    let (base, mut requests, _tasks) = studio_mock(upstream, false).await;
    let request = delete("/gemini/v1/files/files/f");
    let app = family::file_app("gemini", "gemini/gemini-2.5-flash", &base);
    let (status, error) = answer_of(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, expected, "{error}");
    assert_eq!(error.pointer("/error/code").unwrap(), expected.as_str());
    assert!(error.pointer("/error/param").unwrap().is_null());
    let kind = if expected == StatusCode::NOT_FOUND {
        "invalid_request_error"
    } else {
        "internal_server_error"
    };
    assert_eq!(error.pointer("/error/type").unwrap(), kind);
    assert_eq!(requests.try_recv().unwrap().3, Method::DELETE);
}
