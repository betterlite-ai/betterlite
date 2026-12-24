use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as SyncMutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use betterlite_config::sections::settings::{JsonValue, Section};
use betterlite_server_mcp::proxy_config_state::snapshot::ConfigWithBaseline;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use betterlite_server_spend::cost_settings_routes::port::{
    ConfigOverlayPort, ConfigOverlayPortError, ConfigSnapshot, LitellmSettingUpdate,
};
use futures_util::FutureExt as _;
use futures_util::future::BoxFuture;
use rstest::rstest;
use tokio::sync::{Mutex, Notify, OwnedSemaphorePermit};
use tokio::task::yield_now;
use tokio::time::{advance, timeout};

use super::{
    LiveCostSettings, MARGIN_PATH, OverlapScenario, OverlayFailure, SWITCH_KEY, SWITCH_PATH,
    SharedOverlayPort, overlap_scenario, parse_json, route_request, routes, send_request, settings,
};
use crate::settings_api::fixtures::ports::Ports;

struct SnapshotOverlay {
    config: Arc<Mutex<ProxyConfigState>>,
    reloads: AtomicUsize,
    resume: Option<Notify>,
}

#[async_trait]
impl SharedOverlayPort for SnapshotOverlay {
    async fn reload_config(&self) -> Result<ConfigWithBaseline, OverlayFailure> {
        self.reloads.fetch_add(1, Ordering::SeqCst);
        if let Some(resume) = &self.resume {
            resume.notified().await;
        }
        let values = self.config.lock().await.snapshot();
        Ok(ConfigWithBaseline::with_baseline(values.clone(), values))
    }

    async fn serve_pass_through_endpoints(
        &self,
        _endpoints: &[JsonValue],
    ) -> Result<(), OverlayFailure> {
        Ok(())
    }
}

fn patch_router(
    scenario: &OverlapScenario,
    overlay: &Arc<SnapshotOverlay>,
    port: Arc<dyn ConfigOverlayPort>,
) -> Router {
    let mut state = settings(&scenario.setup.overlay);
    state.cost = port;
    routes(state, Arc::<SnapshotOverlay>::clone(overlay)).keyed
}

async fn assert_switch(scenario: &OverlapScenario, router: &Router, enabled: bool) {
    let stored = scenario.recorded.stored(Section::LitellmSettings).unwrap();
    let expected = JsonValue::Bool(enabled);
    assert_eq!(stored.get(SWITCH_KEY), Some(&expected));
    let state = scenario.setup.config.lock().await;
    assert_eq!(state.litellm_settings.get(SWITCH_KEY), Some(&expected));
    let switch = state
        .snapshot
        .get("litellm_settings")
        .and_then(|section| section.get(SWITCH_KEY));
    assert_eq!(switch, Some(&expected));
    drop(state);
    let get = route_request("GET", SWITCH_PATH, Body::empty());
    let (status, body) = send_request(router, get).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.get("enabled"), Some(&expected));
}

#[tokio::test]
async fn live_effects_queued_switch_patch_reloads_the_committed_value() {
    let scenario = overlap_scenario(false).await;
    let overlay = Arc::new(SnapshotOverlay {
        config: Arc::clone(&scenario.setup.config),
        reloads: AtomicUsize::new(0),
        resume: None,
    });
    let first = patch_router(&scenario, &overlay, Arc::new(scenario.setup.cost()));
    let other = patch_router(&scenario, &overlay, Arc::new(scenario.setup.cost()));
    let enable = route_request("PATCH", SWITCH_PATH, Body::from(r#"{"enabled":true}"#));
    let disable = route_request("PATCH", SWITCH_PATH, Body::from(r#"{"enabled":false}"#));
    let mut pending = Box::pin(send_request(&first, enable));
    assert!(pending.as_mut().now_or_never().is_none());
    timeout(Duration::from_secs(5), scenario.reached.notified())
        .await
        .unwrap();
    let mut queued = Box::pin(send_request(&other, disable));
    assert!(queued.as_mut().now_or_never().is_none());
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 1);
    scenario.release.notify_one();
    assert_eq!(pending.await.0, StatusCode::OK);
    assert_switch(&scenario, &first, true).await;
    let (status, body) = queued.await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, parse_json(r#"{"enabled":false}"#));
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 2);
    assert_switch(&scenario, &other, false).await;
}

#[tokio::test(start_paused = true)]
async fn live_effects_queued_patch_times_out_during_reload() {
    let scenario = overlap_scenario(false).await;
    let overlay = Arc::new(SnapshotOverlay {
        config: Arc::clone(&scenario.setup.config),
        reloads: AtomicUsize::new(0),
        resume: Some(Notify::new()),
    });
    let router = patch_router(&scenario, &overlay, Arc::new(scenario.setup.cost()));
    let margin = route_request("PATCH", MARGIN_PATH, Body::from(r#"{"openai":0.5}"#));
    let mut first = Box::pin(send_request(&router, margin));
    assert!(first.as_mut().now_or_never().is_none());
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 1);
    let enable = route_request("PATCH", SWITCH_PATH, Body::from(r#"{"enabled":true}"#));
    let mut queued = Box::pin(send_request(&router, enable));
    assert!(queued.as_mut().now_or_never().is_none());
    yield_now().await;
    advance(Duration::from_millis(9_999)).await;
    assert!(queued.as_mut().now_or_never().is_none());
    advance(Duration::from_millis(2)).await;
    let (status, body) = timeout(Duration::from_millis(1), queued).await.unwrap();
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        body,
        parse_json(
            r#"{"detail":{"error":"Failed to update setting: the config could not be saved"}}"#
        )
    );
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 1);
    assert!(scenario.reached.notified().now_or_never().is_none());
    assert_eq!(scenario.setup.overrides.get(SWITCH_KEY), None);
    assert_switch(&scenario, &router, false).await;
    scenario.release.notify_one();
    overlay.resume.as_ref().unwrap().notify_one();
    assert_eq!(first.await.0, StatusCode::OK);
    assert_switch(&scenario, &router, false).await;
}

type PendingPatch = BoxFuture<'static, (StatusCode, JsonValue)>;

struct DelayedPublisher {
    live: LiveCostSettings,
    later: SyncMutex<Option<PendingPatch>>,
}

#[async_trait]
impl ConfigOverlayPort for DelayedPublisher {
    async fn acquire_writer(&self) -> Result<OwnedSemaphorePermit, ConfigOverlayPortError> {
        self.live.acquire_writer().await
    }

    fn database_connected(&self) -> bool {
        self.live.database_connected()
    }

    async fn store_model_in_db(&self) -> bool {
        self.live.store_model_in_db().await
    }

    fn block_unpriced(&self) -> bool {
        self.live.block_unpriced()
    }

    async fn reload_config(&self) -> Result<ConfigSnapshot, ConfigOverlayPortError> {
        self.live.reload_config().await
    }

    async fn save_config(&self, config: &mut ConfigSnapshot) -> Result<(), ConfigOverlayPortError> {
        self.live.save_config(config).await
    }

    fn publish_setting(&self, update: LitellmSettingUpdate) {
        // Poll the next PATCH exactly between this save returning and its publication.
        let mut queued = self.later.lock().unwrap();
        let pending = queued.as_mut().unwrap();
        assert!(pending.as_mut().now_or_never().is_none());
        drop(queued);
        self.live.publish_setting(update);
    }
}

#[tokio::test]
async fn live_effects_later_patch_waits_for_earlier_publication() {
    let scenario = overlap_scenario(true).await;
    let overlay = Arc::new(SnapshotOverlay {
        config: Arc::clone(&scenario.setup.config),
        reloads: AtomicUsize::new(0),
        resume: None,
    });
    let other = patch_router(&scenario, &overlay, Arc::new(scenario.setup.cost()));
    let later = async move {
        let disable = route_request("PATCH", SWITCH_PATH, Body::from(r#"{"enabled":false}"#));
        send_request(&other, disable).await
    }
    .boxed();
    let delayed = Arc::new(DelayedPublisher {
        live: scenario.setup.cost(),
        later: SyncMutex::new(Some(later)),
    });
    let first = patch_router(
        &scenario,
        &overlay,
        Arc::<DelayedPublisher>::clone(&delayed),
    );
    let enable = route_request("PATCH", SWITCH_PATH, Body::from(r#"{"enabled":true}"#));
    scenario.release.notify_one();
    let (status, body) = send_request(&first, enable).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, parse_json(r#"{"enabled":true}"#));
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 1);
    assert_switch(&scenario, &first, true).await;
    let queued = delayed.later.lock().unwrap().take().unwrap();
    assert_eq!(queued.await.0, StatusCode::OK);
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 2);
    assert_switch(&scenario, &first, false).await;
}

#[rstest]
#[case::switch(SWITCH_PATH, r#"{"enabled":true}"#, "Failed to update setting")]
#[case::margin(
    MARGIN_PATH,
    r#"{"openai":0.5}"#,
    "Failed to update cost margin config"
)]
#[tokio::test]
async fn live_effects_writer_failure_prevents_reload_and_publication(
    #[case] path: &str,
    #[case] payload: &'static str,
    #[case] prefix: &str,
) {
    let scenario = overlap_scenario(false).await;
    let overlay = Arc::new(SnapshotOverlay {
        config: Arc::clone(&scenario.setup.config),
        reloads: AtomicUsize::new(0),
        resume: None,
    });
    let ports = Arc::new(Ports::default());
    ports.database.store(true, Ordering::SeqCst);
    ports.enabled.store(true, Ordering::SeqCst);
    ports.fail_writer.store(true, Ordering::SeqCst);
    let router = patch_router(&scenario, &overlay, Arc::<Ports>::clone(&ports));
    let request = route_request("PATCH", path, Body::from(payload));
    let (status, body) = send_request(&router, request).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let error = body.get("detail").unwrap().get("error").unwrap();
    assert_eq!(
        error.as_str().unwrap(),
        format!("{prefix}: the config could not be saved")
    );
    assert_eq!(overlay.reloads.load(Ordering::SeqCst), 0);
    assert!(ports.costs.lock().unwrap().is_empty());
    assert!(ports.published.lock().unwrap().is_empty());
}
