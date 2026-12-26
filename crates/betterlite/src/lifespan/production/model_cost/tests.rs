#![cfg(test)]

use std::collections::VecDeque;
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::catalog_source::Settings;
use betterlite_core::model_catalog_fetch::TokioSleep;
use betterlite_models::catalog::BundledCatalog;
use betterlite_models::fetch_policy::client::{
    CatalogClient, CatalogClientError, CatalogRequest, FetchErrorKind,
};
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::reload::{CatalogService, NoRuntimeRegistrations};
use betterlite_models::source::SourceKind;
use betterlite_server_ops::periodic_reloads::sources::{JitterFactory as _, catalog_service};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{CostMapSeed, seed_cost_map};
use betterlite_server_ops::periodic_reloads::sources::{CatalogJitter, CatalogJitterSource};

const URL: &str = "https://catalog.test/model_prices.json";

#[derive(Debug, thiserror::Error)]
#[error("the scripted catalog has no answer left")]
struct NoAnswer;

impl CatalogClientError for NoAnswer {
    fn kind(&self) -> FetchErrorKind {
        FetchErrorKind::Transport
    }
}

// answers each request with the next scripted response and counts the requests
struct ScriptedCatalog {
    answers: Mutex<VecDeque<FetchResponse>>,
    requests: AtomicUsize,
}

impl ScriptedCatalog {
    fn answering(answers: Vec<FetchResponse>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(VecDeque::from(answers)),
            requests: AtomicUsize::new(0),
        })
    }

    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn answer(&self) -> Result<FetchResponse, NoAnswer> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        answers.pop_front().ok_or(NoAnswer)
    }
}

impl CatalogClient for ScriptedCatalog {
    type Error = NoAnswer;

    fn get(&self, _request: &CatalogRequest) -> Result<FetchResponse, NoAnswer> {
        self.answer()
    }

    fn get_async(
        &self,
        _request: &CatalogRequest,
    ) -> impl Future<Output = Result<FetchResponse, NoAnswer>> + Send {
        ready(self.answer())
    }
}

struct Seeding {
    service: Arc<CatalogService>,
    client: Arc<ScriptedCatalog>,
    tasks: TaskTracker,
    cancel: CancellationToken,
}

impl Seeding {
    fn new(local: bool, answers: Vec<FetchResponse>) -> Self {
        let settings = Settings {
            local,
            url: URL.to_owned(),
        };
        Self {
            service: catalog_service(&settings, Arc::default(), Arc::new(NoRuntimeRegistrations)),
            client: ScriptedCatalog::answering(answers),
            tasks: TaskTracker::new(),
            cancel: CancellationToken::new(),
        }
    }

    fn seed(&self) -> CostMapSeed<ScriptedCatalog, TokioSleep, CatalogJitterSource> {
        CostMapSeed {
            service: Arc::clone(&self.service),
            client: Arc::clone(&self.client),
            sleeper: Arc::new(TokioSleep),
            jitter: CatalogJitter::try_new().expect("the jitter seeds").create(),
            tasks: self.tasks.clone(),
            cancel: self.cancel.clone(),
        }
    }
}

// the bundled asset passes the shrink check against itself, so a served copy is adopted as the remote map
fn served_bundled_map() -> FetchResponse {
    let body = (BundledCatalog::default().asset)().expect("the bundled asset reads");
    FetchResponse::new(200, Vec::new(), body)
}

#[tokio::test(start_paused = true)]
async fn catalog_seed_local_service_seeds_the_bundled_map_and_spawns_nothing() {
    let seeding = Seeding::new(true, Vec::new());
    seed_cost_map(seeding.seed()).await;
    let snapshot = seeding.service.current.load();
    assert!(!snapshot.catalog.entries.is_empty());
    assert!(!snapshot.cost_map.entries.is_empty());
    assert_eq!(snapshot.provenance.kind, SourceKind::Local);
    assert_eq!(snapshot.provenance.url, None);
    assert_eq!(seeding.client.requests(), 0);
    assert!(seeding.tasks.is_empty());
}

#[tokio::test(start_paused = true)]
async fn catalog_seed_remote_body_is_adopted_with_its_url() {
    let seeding = Seeding::new(false, vec![served_bundled_map()]);
    seed_cost_map(seeding.seed()).await;
    let snapshot = seeding.service.current.load();
    assert_eq!(snapshot.provenance.kind, SourceKind::Remote);
    assert_eq!(snapshot.provenance.url.as_deref(), Some(URL));
    assert_eq!(snapshot.provenance.fallback_reason, None);
    assert!(!snapshot.cost_map.entries.is_empty());
    assert_eq!(seeding.client.requests(), 1);
    assert!(seeding.tasks.is_empty());
}

#[tokio::test(start_paused = true)]
async fn catalog_seed_unavailable_remote_seeds_the_bundled_map_and_cancels_its_retry() {
    let unavailable = FetchResponse::new(503, Vec::new(), Vec::new());
    let seeding = Seeding::new(false, vec![unavailable]);
    seed_cost_map(seeding.seed()).await;
    let snapshot = seeding.service.current.load();
    assert_eq!(snapshot.provenance.kind, SourceKind::Local);
    assert_eq!(snapshot.provenance.url.as_deref(), Some(URL));
    assert!(snapshot.provenance.fallback_reason.is_some());
    assert!(!snapshot.catalog.entries.is_empty());
    assert_eq!(seeding.tasks.len(), 1);
    let cancelled_at = Instant::now();
    seeding.cancel.cancel();
    seeding.tasks.close();
    seeding.tasks.wait().await;
    assert_eq!(cancelled_at.elapsed(), Duration::ZERO);
    assert_eq!(seeding.client.requests(), 1);
    assert!(Arc::ptr_eq(&seeding.service.current.load(), &snapshot));
}
