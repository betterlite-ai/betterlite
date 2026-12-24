use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use tower::ServiceExt as _;

use super::support;
use crate::routes::router;
use crate::routes::tests::state_for;
use crate::state::ServerState;

// the fake answers the hosted name from the lookup the production opener already holds
fn install(state: &ServerState, fake: &Arc<RecordingReader>) {
    let hosted = Some(vec![String::from("AZURE_API_KEY")]);
    let faked = live_with_reader(Arc::clone(fake), hosted, Arc::default());
    let manager = faked
        .lookup
        .manager
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    *state
        .shared
        .live_secrets
        .lookup
        .manager
        .write()
        .unwrap_or_else(PoisonError::into_inner) = manager;
}

async fn upstream_key(state: &Arc<ServerState>) -> String {
    let serving = serve(reply("200 OK", &[], "vault content"), Duration::ZERO).unwrap();
    state.shared.live_secrets.environment.lock().await.extend([
        (
            String::from("AZURE_API_BASE"),
            format!("http://{}", serving.address),
        ),
        (
            String::from("AZURE_API_VERSION"),
            String::from("2024-02-01"),
        ),
    ]);
    let request = support::request(
        "GET",
        "/azure/v1/files/f1/content",
        None,
        &[("authorization", "Bearer sk-test")],
        None,
    );
    let app = router(Arc::clone(state), Router::new(), Router::new());
    let (status, _, body) = support::read(app.oneshot(request).await.unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let seen = serving.finish().unwrap();
    seen.head
        .lines()
        .find_map(|line| line.strip_prefix("api-key: "))
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn live_azure_files_key_comes_from_the_manager_on_every_request() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("general_settings:\n  master_key: sk-test\n")
    .unwrap();
    let state = state_for(&config);
    let fake = Arc::new(RecordingReader::default());
    fake.answers
        .lock()
        .unwrap()
        .insert(String::from("AZURE_API_KEY"), String::from("vault-key"));
    install(&state, &fake);
    assert_eq!(upstream_key(&state).await, "vault-key");
    fake.answers
        .lock()
        .unwrap()
        .insert(String::from("AZURE_API_KEY"), String::from("rotated-key"));
    assert_eq!(upstream_key(&state).await, "rotated-key");
}
