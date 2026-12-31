use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::error::SecretTextError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::super::queue::eden_id;
use super::super::videos::eden_generation;
use super::super::{Calls, caller, eden_failure};
use super::{EdenRead, Json, Params, VideoRouterError, eden_video_request};
use crate::routes::tests::{executor_and_shared, router, state_for, state_in};
use crate::state::ServerState;
use betterlite_core::api::video_generation_call::VideoGenerationRequest;
use betterlite_models::resolution::CatalogTables;

const KEY: &str = "EDENAI_API_KEY";
const BASE: &str = "EDENAI_API_BASE";

#[rstest]
#[case::decoded(None, "edenai", true)]
#[case::overridden(Some("openai"), "edenai", false)]
#[case::explicit(Some("edenai"), "openai", true)]
#[case::unrelated(None, "openai", false)]
fn live_video_selection(
    #[case] provider: Option<&str>,
    #[case] encoded: &str,
    #[case] expected: bool,
) {
    let id = encode_video_id_with_provider("video_lake", encoded, None);
    assert_eq!(eden_id(provider, &id), expected);
}

fn managed_video() -> (Arc<ServerState>, Arc<RecordingReader>) {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let (executor, mut shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let reader = Arc::new(RecordingReader::default());
    shared.live_secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY.to_owned(), BASE.to_owned()]),
        Arc::default(),
    );
    let server = Arc::new(ServerState::new(
        &config,
        Arc::new(executor),
        Arc::new(shared),
    ));
    (server, reader)
}

#[rstest]
#[case::inferred("edenai/pruna/p-video", None, true)]
#[case::explicit("pruna/p-video", Some("edenai"), true)]
#[case::unrelated("openai/sora-2", None, false)]
#[case::default("", None, false)]
fn live_generation_selection(
    #[case] model: &str,
    #[case] provider: Option<&str>,
    #[case] expected: bool,
) {
    let (state, _reader) = managed_video();
    let tables = CatalogTables::new(Arc::clone(&state.shared.model_cost));
    let snapshot = tables.model_cost.load();
    let mut request = VideoGenerationRequest::new("lake".to_owned());
    request.model = Some(model.to_owned());
    request.custom_llm_provider = provider.map(str::to_owned);
    assert_eq!(
        eden_generation(&request, &tables.context(&snapshot)),
        expected
    );
}

#[rstest]
#[case::unrelated(false, None, "{}", &[])]
#[case::mock(true, Some(Json::Bool(true)), "{}", &[])]
#[case::passed(true, None, r#"{"api_base":"https://mock","api_key":"sk-test"}"#, &[])]
#[case::base(true, None, r#"{"api_base":"https://mock"}"#, &[KEY])]
#[case::key(true, None, r#"{"api_key":"sk-test"}"#, &[BASE])]
#[case::empty(true, Some(Json::Null), r#"{"api_base":"","api_key":""}"#, &[KEY, BASE])]
#[tokio::test]
async fn live_video_lookup(
    #[case] selected: bool,
    #[case] mock: Option<Json>,
    #[case] fields: &str,
    #[case] expected: &[&str],
) {
    let (state, reader) = managed_video();
    reader
        .answers
        .lock()
        .unwrap()
        .insert(KEY.to_owned(), "hosted".to_owned());
    let calls = Calls {
        caller: caller(&state).unwrap(),
        logging: Mutex::new(None),
        now: state.virtual_key_auth.clock.now().fixed_offset(),
        state,
    };
    let params: Params = serde_json::from_str(fields).unwrap();
    calls
        .eden(selected, &params, None, mock.as_ref())
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), expected);
}

#[tokio::test]
async fn live_video_missing_key() {
    let (server, reader) = managed_video();
    let app = router(server, Router::new(), Router::new());
    let response = app
        .oneshot(eden_video_request(EdenRead::Status))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(*reader.reads.lock().unwrap(), [KEY]);
}

#[tokio::test]
async fn live_eden_video_rotation() {
    let (server, reader) = managed_video();
    let app = router(server, Router::new(), Router::new());
    status_exchange(app.clone(), &reader, "first").await;
    status_exchange(app, &reader, "second").await;
    assert_eq!(*reader.reads.lock().unwrap(), [KEY, BASE, KEY, BASE]);
}

async fn status_exchange(app: Router, reader: &RecordingReader, key: &str) {
    let (media, body) = EdenRead::Status.response();
    let wire = reply("200 OK", &[("content-type", media)], body);
    let upstream = serve(wire, Duration::ZERO).unwrap();
    *reader.answers.lock().unwrap() = BTreeMap::from([
        (KEY.to_owned(), key.to_owned()),
        (BASE.to_owned(), format!("http://{}/v3", upstream.address)),
    ]);
    let response = app
        .oneshot(eden_video_request(EdenRead::Status))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {key}\r\n"))
    );
}

pub(super) fn eden_video_router(base: &str) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let state = state_for(&config);
    state
        .shared
        .live_secrets
        .environment
        .try_lock()
        .unwrap()
        .extend([
            (BASE.to_owned(), base.to_owned()),
            (KEY.to_owned(), "eden-key".to_owned()),
        ]);
    router(state, Router::new(), Router::new())
}

pub(super) fn eden_media_router(model: &str, base: &str) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nenvironment_variables: {{EDENAI_API_BASE: '{base}', EDENAI_API_KEY: sk-eden-test}}\nmodel_list:\n  - model_name: media\n    litellm_params: {{model: edenai/{model}, api_key: sk-eden-test}}\n",
    );
    let pairs = [
        ("EDENAI_API_BASE", base),
        ("EDENAI_API_KEY", "sk-other-key"),
    ];
    let environment = pairs.map(|(key, value)| (key.to_owned(), value.to_owned()));
    let config = ConfigLoader {
        lookup: BTreeMap::from(environment.clone()),
    }
    .load(&source)
    .unwrap();
    let state = state_in(&config, BTreeMap::from(environment.clone()));
    state
        .shared
        .live_secrets
        .environment
        .try_lock()
        .unwrap()
        .extend(environment);
    router(state, Router::new(), Router::new())
}

#[test]
fn live_video_secret_error() {
    let source = SecretTextError::Lookup {
        name: KEY.to_owned(),
        source: SecretLookupError::EnvironmentVariableMissing {
            name: "private".to_owned(),
        },
    };
    let VideoRouterError::Mapped { class, message } = eden_failure(&source) else {
        panic!("expected a mapped Eden AI failure");
    };
    assert_eq!(class.metadata().status_code, 500);
    assert_eq!(class.metadata().provider.as_deref(), Some("edenai"));
    assert!(message.contains(KEY));
    assert!(!message.contains("private"));
}
