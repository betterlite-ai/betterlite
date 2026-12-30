use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::catalog_source;
use betterlite_config::types::ProxyTrust;
use betterlite_core::model_catalog_fetch::HttpFetch;
use betterlite_models::catalog::{BundledCatalog, CatalogError};
use betterlite_models::fetch_policy::client::{
    CatalogClient, CatalogClientError, CatalogRequest, FetchErrorKind,
};
use betterlite_models::fetch_policy::response::FetchResponse;
use betterlite_models::fetch_policy::retry::{CatalogSleeper, JitterSource};
use betterlite_models::reload::{
    CatalogService, FetchLimits, NoRuntimeRegistrations, ReloadOutcome,
};
use betterlite_models::source::{CatalogSource, CatalogStore};
use rand::SeedableRng as _;
use rand::rngs::StdRng;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::periodic_reloads::sources::{
    self, CatalogJitter, CatalogServiceSource, JitterFactory, ModelCostMapSource as _,
    catalog_service,
};
use crate::reload_routes::ports::CatalogReload as _;

use super::support::moment;

const URL: &str = "https://catalog.test/model.json";

type TestService = CatalogService<fn() -> Result<Vec<u8>, CatalogError>>;

#[derive(Debug, thiserror::Error)]
#[error("{detail}")]
struct TransportError {
    detail: String,
}

impl CatalogClientError for TransportError {
    fn kind(&self) -> FetchErrorKind {
        FetchErrorKind::Transport
    }
}

struct ScriptedClient {
    replies: Mutex<VecDeque<Result<FetchResponse, TransportError>>>,
    calls: AtomicUsize,
}

impl ScriptedClient {
    fn ok() -> Self {
        Self::new(Ok(FetchResponse::new(
            200,
            Vec::new(),
            catalog_body(60).into_bytes(),
        )))
    }

    fn unreachable(detail: &str) -> Self {
        Self::new(Err(TransportError {
            detail: detail.to_owned(),
        }))
    }

    fn new(reply: Result<FetchResponse, TransportError>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from([reply])),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn next(&self) -> Result<FetchResponse, TransportError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| {
                Err(TransportError {
                    detail: "unscripted request".to_owned(),
                })
            })
    }
}

impl CatalogClient for ScriptedClient {
    type Error = TransportError;

    fn get(&self, _request: &CatalogRequest) -> Result<FetchResponse, TransportError> {
        self.next()
    }

    fn get_async(
        &self,
        _request: &CatalogRequest,
    ) -> impl Future<Output = Result<FetchResponse, TransportError>> + Send {
        ready(self.next())
    }
}

struct NoSleeper;

impl CatalogSleeper for NoSleeper {
    fn sleep(&self, _seconds: Decimal) -> impl Future<Output = ()> + Send {
        ready(())
    }
}

struct ZeroJitter;

impl JitterSource for ZeroJitter {
    fn unit_interval(&mut self) -> Decimal {
        Decimal::ZERO
    }
}

struct ZeroJitters;

impl JitterFactory for ZeroJitters {
    type Jitter = ZeroJitter;

    fn create(&self) -> ZeroJitter {
        ZeroJitter
    }
}

fn catalog_body(count: usize) -> String {
    let entries = (0..count)
        .map(|index| format!("\"test-{index:02}\":{{\"litellm_provider\":\"openai\"}}"))
        .collect::<Vec<_>>()
        .join(",");
    format!("{{{entries}}}")
}

fn service() -> Arc<TestService> {
    let asset: fn() -> Result<Vec<u8>, CatalogError> = || Ok(catalog_body(60).into_bytes());
    Arc::new(CatalogService {
        source: CatalogSource::Remote {
            url: URL.to_owned(),
        },
        bundled: Mutex::new(BundledCatalog {
            asset,
            cached: None,
        }),
        clock: Arc::new(|| moment(1)),
        registrations: Arc::new(NoRuntimeRegistrations),
        current: Arc::default(),
    })
}

fn limits() -> FetchLimits {
    FetchLimits {
        timeout: Duration::from_secs(5),
        max_attempts: 1_u32,
    }
}

#[tokio::test]
async fn a_successful_fetch_returns_the_reloaded_catalog() {
    let source = CatalogServiceSource {
        service: service(),
        limits: limits(),
        client: Arc::new(ScriptedClient::ok()),
        sleeper: Arc::new(NoSleeper),
        jitter: ZeroJitters,
    };
    let ReloadOutcome::Reloaded(snapshot) = source.refetch_cost_map().await else {
        panic!("a scripted 200 should reload the catalog");
    };
    assert_eq!(snapshot.catalog.adopted_size, 60);
}

#[tokio::test]
async fn an_unreachable_fetch_returns_unavailable() {
    let client = Arc::new(ScriptedClient::unreachable("the connection was refused"));
    let source = CatalogServiceSource {
        service: service(),
        limits: limits(),
        client: Arc::clone(&client),
        sleeper: Arc::new(NoSleeper),
        jitter: ZeroJitters,
    };
    let ReloadOutcome::Unavailable(unavailable) = source.refetch_cost_map().await else {
        panic!("a scripted transport error should leave the cost map unavailable");
    };
    assert_eq!(client.calls(), 1);
    assert!(unavailable.reason.contains("the connection was refused"));
}

#[rstest]
#[case::local(true, CatalogSource::Local)]
#[case::remote(false, CatalogSource::Remote { url: URL.to_owned() })]
fn catalog_service_follows_the_source_settings(
    #[case] local: bool,
    #[case] expected: CatalogSource,
) {
    let settings = catalog_source::Settings {
        local,
        url: URL.to_owned(),
    };
    let store = Arc::new(CatalogStore::default());
    let service = catalog_service(&settings, Arc::clone(&store));
    assert_eq!(service.source, expected);
    assert!(Arc::ptr_eq(&service.current, &store));
}

#[tokio::test]
async fn catalog_reload_current_answers_the_service_snapshot() {
    let catalog = service();
    let source = CatalogServiceSource {
        service: Arc::clone(&catalog),
        limits: limits(),
        client: Arc::new(ScriptedClient::ok()),
        sleeper: Arc::new(NoSleeper),
        jitter: ZeroJitters,
    };
    assert!(Arc::ptr_eq(&source.current(), &catalog.current.load()));
}

#[tokio::test]
async fn catalog_reload_adopts_a_fetched_map_into_the_service() {
    let catalog = service();
    let client = Arc::new(ScriptedClient::ok());
    let source = CatalogServiceSource {
        service: Arc::clone(&catalog),
        limits: limits(),
        client: Arc::clone(&client),
        sleeper: Arc::new(NoSleeper),
        jitter: ZeroJitters,
    };
    let before = source.current();
    let ReloadOutcome::Reloaded(snapshot) = source.reload().await else {
        panic!("a scripted 200 should reload the catalog");
    };
    assert_eq!(client.calls(), 1);
    assert_eq!(snapshot.catalog.adopted_size, 60);
    assert!(!Arc::ptr_eq(&before, &snapshot));
    assert!(Arc::ptr_eq(&source.current(), &snapshot));
    assert!(Arc::ptr_eq(&catalog.current.load(), &snapshot));
}

#[tokio::test]
async fn catalog_reload_keeps_the_snapshot_when_the_fetch_fails() {
    let catalog = service();
    let source = CatalogServiceSource {
        service: Arc::clone(&catalog),
        limits: limits(),
        client: Arc::new(ScriptedClient::unreachable("the connection was refused")),
        sleeper: Arc::new(NoSleeper),
        jitter: ZeroJitters,
    };
    let before = source.current();
    let ReloadOutcome::Unavailable(_) = source.reload().await else {
        panic!("a scripted transport error should leave the cost map unavailable");
    };
    assert!(Arc::ptr_eq(&source.current(), &before));
}

#[test]
fn catalog_source_builds_over_the_given_service() {
    let settings = catalog_source::Settings {
        local: true,
        url: URL.to_owned(),
    };
    let catalog = catalog_service(&settings, Arc::default());
    let fetch = Arc::new(HttpFetch::new(ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let source = sources::catalog_source(Arc::clone(&catalog), Arc::clone(&fetch)).unwrap();
    assert!(Arc::ptr_eq(&source.service, &catalog));
    assert!(Arc::ptr_eq(&source.client, &fetch));
    assert_eq!(source.limits, FetchLimits::default());
}

#[rstest]
#[case::zero_seed(0_u64)]
#[case::one_seed(1_u64)]
#[case::small_seed(7_u64)]
#[case::max_seed(u64::MAX)]
fn catalog_jitter_stays_below_one(#[case] seed: u64) {
    let factory = CatalogJitter {
        random: Mutex::new(StdRng::seed_from_u64(seed)),
    };
    let mut source = factory.create();
    let mut nonzero = false;
    for _ in 0_u32..256_u32 {
        let draw = source.unit_interval();
        assert!(draw >= Decimal::ZERO);
        assert!(draw < Decimal::ONE);
        nonzero |= draw > Decimal::ZERO;
    }
    assert!(nonzero);
    let mut forked = factory.create();
    let forked_draw = forked.unit_interval();
    assert!(forked_draw >= Decimal::ZERO);
    assert!(forked_draw < Decimal::ONE);
}
