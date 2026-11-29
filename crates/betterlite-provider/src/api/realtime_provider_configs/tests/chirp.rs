use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_core::api::realtime_contracts::config::BaseRealtimeConfig as _;
use betterlite_core::api::realtime_contracts::transport::{RealtimeBackend as _, RealtimeMessage};
use betterlite_core::api::vertex_chirp::target::AccessTokenResolver;
use betterlite_vertex::chirp_backend::lifecycle::ChirpClock as _;
use tokio::time::timeout;

use super::super::chirp::{ChirpSession, SystemChirpClock};
use super::super::{ProviderRealtimeConfigs, RealtimeProviderConfig};
use super::support::{
    CHIRP_MODEL, CONFIGURE_COMMAND, CONFIGURED_EVENT, ChirpRecorder, FixedToken, LOCATION, PROJECT,
    RecordedTarget, chirp_backends, headers, secret, settings, wait_for,
};
use crate::api::realtime_websocket_session::{RealtimeConfigs as _, VertexConfigRequest};

#[test]
fn the_system_clock_reads_the_process_instant() {
    let clock = SystemChirpClock;
    let now = clock.now();
    assert!(now <= Instant::now());
}

async fn chirp_session() -> (
    Arc<ChirpRecorder>,
    Arc<RealtimeProviderConfig>,
    ChirpSession,
) {
    let (recorder, backends) = chirp_backends();
    let configs = ProviderRealtimeConfigs {
        settings: settings(),
        chirps: backends,
    };
    let token = secret("tok");
    let resolver: Arc<dyn AccessTokenResolver> = Arc::new(FixedToken);
    let config = configs
        .vertex_config(VertexConfigRequest {
            model: CHIRP_MODEL,
            access_token: &token,
            resolve_access_token: &resolver,
            project: PROJECT,
            location: Some(LOCATION),
        })
        .expect("the chirp model builds the chirp config");
    assert!(matches!(config.as_ref(), RealtimeProviderConfig::Chirp(_)));
    let url = config.get_complete_url(None, CHIRP_MODEL, None);
    let caller_headers = headers();
    let session = config
        .open_backend(&url, &caller_headers)
        .await
        .expect("the backend opens")
        .expect("Chirp opens its own backend");
    (recorder, config, session)
}

#[tokio::test]
async fn a_chirp_model_opens_its_backend_over_the_factory() {
    let (recorder, config, mut session) = chirp_session().await;
    assert!(!config.requires_session_configuration());
    assert_eq!(config.session_configuration_request(CHIRP_MODEL), None);
    assert_eq!(
        recorder.opened(),
        0,
        "the speech client opens with the first audio"
    );
    session
        .send(RealtimeMessage::Text(CONFIGURE_COMMAND.to_owned()))
        .await
        .expect("the configure command is accepted");
    let configured = timeout(Duration::from_secs(5), session.recv(None))
        .await
        .expect("the configured event arrives")
        .expect("the backend answers");
    assert_eq!(
        configured,
        RealtimeMessage::Text(CONFIGURED_EVENT.to_owned())
    );
    assert_eq!(
        recorder.opened(),
        0,
        "a configure command does not open a stream"
    );
}

#[tokio::test]
async fn the_chirp_adapter_sends_audio_through_the_speech_stream() {
    let (recorder, _config, mut session) = chirp_session().await;
    session
        .send(RealtimeMessage::Text(CONFIGURE_COMMAND.to_owned()))
        .await
        .expect("the configure command is accepted");
    session
        .send(RealtimeMessage::Binary(vec![1, 2, 3]))
        .await
        .expect("the audio is accepted");
    wait_for(|| recorder.audio().len(), 1).await;
    assert_eq!(recorder.audio(), vec![vec![1, 2, 3]]);
    assert_eq!(
        recorder.configured(),
        vec![true, false],
        "the first request carries the configuration and the second is audio"
    );
    assert_eq!(
        recorder.targets(),
        vec![RecordedTarget {
            api_endpoint: "us-central1-speech.googleapis.com".to_owned(),
            recognizer: "projects/project/locations/us-central1/recognizers/_".to_owned(),
        }]
    );
    assert_eq!(recorder.tokens(), vec!["tok".to_owned()]);
}

#[tokio::test]
async fn a_closed_chirp_session_refuses_commands_with_the_backend_text() {
    let (_recorder, _config, mut session) = chirp_session().await;
    session.close().await.expect("the session closes");
    let error = session
        .send(RealtimeMessage::Text(CONFIGURE_COMMAND.to_owned()))
        .await
        .expect_err("a closed session refuses commands");
    assert_eq!(
        error.message, "the Speech-to-Text session closed with code 1000",
        "the ChirpBackendError keeps its text in the WebSocketError"
    );
}
