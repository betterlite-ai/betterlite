use std::collections::BTreeMap;
use std::future::Future;
use std::io::{Result as IoResult, Write};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::EnvironmentLookup;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::alert_settings::types::{
    AlertType, AlertTypeConfig, DEFAULT_ALERT_TYPES, SlackAlertingArgs,
};
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::alert_settings::records::{AlertQueueItem, AlertText};
use betterlite_logging::batch::logger::DEFAULT_FLUSH_INTERVAL_SECONDS;
use betterlite_logging::budget_email::BudgetEmailError;
use betterlite_logging::budget_email::event::{EntityType, WebhookEvent, WebhookEventType};
use betterlite_logging::hanging_requests::clock::Clock;
use betterlite_logging::http_analytics_loggers::delivery::{Delivery, PostRequest, PostResponse};
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::task::yield_now;
use tokio::time::advance;
use tokio_util::task::TaskTracker;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::MakeWriter;

use crate::alerting::runtime::email::LegacyEmailPort;
use crate::alerting::runtime::options::RuntimeOptions;
use crate::alerting::runtime::update::RuntimeUpdate;
use crate::alerting::runtime::{AlertRuntime, RuntimeSnapshot};

pub(super) const TEST_THRESHOLD: f64 = 300.0;
pub(super) const WEBHOOK_URL: &str = "http://webhook.test/alert";
pub(super) const OTHER_WEBHOOK_URL: &str = "http://webhook.test/other";

#[derive(Debug, thiserror::Error)]
#[error("the fake transport failed")]
pub(super) struct FakeError;

#[derive(Clone, Debug)]
pub(super) struct RecordedPost {
    pub(super) url: String,
    pub(super) body: Vec<u8>,
}

#[derive(Clone, Default)]
pub(super) struct FakeDelivery {
    posts: Arc<Mutex<Vec<RecordedPost>>>,
    status: Arc<AtomicU16>,
    panic_next: Arc<AtomicBool>,
}

impl FakeDelivery {
    pub(super) fn answering(status: u16) -> Self {
        Self {
            posts: Arc::new(Mutex::new(Vec::new())),
            status: Arc::new(AtomicU16::new(status)),
            panic_next: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn panic_on_next_post(&self) {
        self.panic_next.store(true, Ordering::SeqCst);
    }

    pub(super) fn posts(&self) -> Vec<RecordedPost> {
        self.posts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn post_count(&self) -> usize {
        self.posts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl Delivery for FakeDelivery {
    type Error = FakeError;

    fn post(
        &self,
        request: PostRequest,
    ) -> impl Future<Output = Result<PostResponse, Self::Error>> + Send {
        let posts = Arc::clone(&self.posts);
        let status = self.status.load(Ordering::SeqCst);
        let raise = self.panic_next.swap(false, Ordering::SeqCst);
        async move {
            posts
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(RecordedPost {
                    url: request.url.to_string(),
                    body: request.body,
                });
            assert!(!raise, "the fake delivery panics on this post");
            Ok(PostResponse {
                status,
                body: Vec::new(),
            })
        }
    }
}

#[derive(Clone)]
pub(super) struct FakeClock {
    seconds: Arc<Mutex<f64>>,
}

impl FakeClock {
    pub(super) fn at(seconds: f64) -> Self {
        Self {
            seconds: Arc::new(Mutex::new(seconds)),
        }
    }

    pub(super) fn advance(&self, seconds: f64) {
        let mut now = self.seconds.lock().unwrap_or_else(PoisonError::into_inner);
        *now = seconds.mul_add(1.0_f64, *now);
    }

    pub(super) fn handle(&self) -> Clock {
        let seconds = Arc::clone(&self.seconds);
        Arc::new(move || *seconds.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[derive(Default)]
pub(super) struct FakeEmailPort {
    budget: Mutex<Vec<(WebhookEvent, AlertType)>>,
    invitations: Mutex<Vec<WebhookEvent>>,
}

impl FakeEmailPort {
    pub(super) fn budget_sends(&self) -> Vec<(WebhookEvent, AlertType)> {
        self.budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(super) fn invitation_sends(&self) -> Vec<WebhookEvent> {
        self.invitations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl LegacyEmailPort for FakeEmailPort {
    async fn send_budget_email(
        &self,
        event: &WebhookEvent,
        alert_type: AlertType,
    ) -> Result<(), BudgetEmailError> {
        self.budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((event.clone(), alert_type));
        Ok(())
    }

    async fn send_key_invitation_email(&self, event: &WebhookEvent) -> bool {
        self.invitations
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event.clone());
        true
    }
}

#[derive(Clone, Default)]
pub(super) struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn contents(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

impl Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl<'writer> MakeWriter<'writer> for LogBuffer {
    type Writer = Self;

    fn make_writer(&'writer self) -> Self::Writer {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .without_time()
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(buffer.clone())
        .finish();
    let guard = set_default(subscriber);
    (buffer, guard)
}

pub(super) fn environment(variables: &[(&str, &str)]) -> Arc<dyn EnvironmentLookup + Send + Sync> {
    let map: BTreeMap<String, String> = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Arc::new(map)
}

pub(super) fn proxied_client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the empty environment resolves a proxy policy"),
    );
    ProxiedClient::outbound(&policy).expect("the pooled client builds")
}

pub(super) fn args(budget_alert_ttl: u32, log_to_console: bool) -> SlackAlertingArgs {
    SlackAlertingArgs {
        daily_report_frequency: 43_200,
        report_check_interval: 300,
        budget_alert_ttl,
        outage_alert_ttl: 60,
        region_outage_alert_ttl: 60,
        minor_outage_alert_threshold: 5,
        major_outage_alert_threshold: 10,
        max_outage_alert_list_size: 10,
        log_to_console,
        daily_user_spend_threshold: None,
        monthly_user_spend_threshold: None,
        spend_anomaly_multiplier: Decimal::from(3_i32),
        spend_anomaly_baseline_days: 7,
        spend_anomaly_min_spend: Decimal::from(10_i32),
        user_spend_check_interval: 3600,
    }
}

pub(super) fn config_for(
    alert_type: AlertType,
    digest: bool,
    digest_interval: u32,
) -> BTreeMap<AlertType, AlertTypeConfig> {
    BTreeMap::from([(
        alert_type,
        AlertTypeConfig {
            digest,
            digest_interval,
        },
    )])
}

pub(super) fn digest_enabled(
    snapshot: &RuntimeSnapshot<FakeDelivery>,
    alert_type: AlertType,
) -> bool {
    snapshot.delivery.digests.digest_enabled(alert_type)
}

pub(super) const fn threshold_bits(snapshot: &RuntimeSnapshot<FakeDelivery>) -> u64 {
    snapshot.settings.alerting_threshold_seconds.to_bits()
}

pub(super) fn update_from(text: &str) -> RuntimeUpdate {
    serde_json::from_str(text).expect("the test update matches RuntimeUpdate")
}

pub(super) fn queue_item(text: &str) -> AlertQueueItem {
    AlertQueueItem {
        url: SecretString::from(WEBHOOK_URL),
        headers: BTreeMap::new(),
        payload: AlertText {
            text: text.to_owned(),
        },
        alert_type: AlertType::LlmExceptions,
        format: None,
    }
}

pub(super) fn hanging_request(request_id: &str) -> IndexMap<String, Json> {
    let mut params = IndexMap::new();
    params.insert("model".to_owned(), Json::Text("gpt-4o".to_owned()));
    params.insert(
        "litellm_call_id".to_owned(),
        Json::Text(request_id.to_owned()),
    );
    params
}

// the paused test clock only moves where the test says; one flush interval is one timer wake-up
pub(super) async fn run_flush_interval(delivery: &FakeDelivery, expected_posts: usize) {
    // let a just-spawned flush task register its sleep before the clock moves
    yield_now().await;
    advance(Duration::from_secs(DEFAULT_FLUSH_INTERVAL_SECONDS)).await;
    for _attempt in 0_i32..64_i32 {
        if delivery.post_count() >= expected_posts {
            return;
        }
        yield_now().await;
    }
    panic!("the flush timer did not deliver {expected_posts} posts");
}

pub(super) fn budget_event() -> WebhookEvent {
    WebhookEvent {
        event: WebhookEventType::BudgetCrossed,
        event_message: "Budget Crossed".to_owned(),
        event_group: EntityType::User,
        spend: Decimal::from(12_i32),
        max_budget: Some(Decimal::from(10_i32)),
        soft_budget: None,
        token: None,
        customer_id: None,
        user_id: Some("user-1".to_owned()),
        team_id: None,
        team_alias: None,
        organization_id: None,
        user_email: Some("user@example.com".to_owned()),
        key_alias: None,
        projected_exceeded_date: None,
        projected_spend: None,
        alert_emails: None,
        max_budget_alert_emails: None,
    }
}

// the constructor inputs every test starts from; the adjusted variant changes one or two options
pub(super) struct Fixture {
    pub(super) environment: Arc<dyn EnvironmentLookup + Send + Sync>,
    pub(super) client: ProxiedClient,
    pub(super) clock: FakeClock,
    pub(super) tasks: TaskTracker,
    pub(super) model_cost: Arc<CatalogStore>,
}

impl Fixture {
    pub(super) fn new(variables: &[(&str, &str)]) -> Self {
        Self {
            environment: environment(variables),
            client: proxied_client(),
            clock: FakeClock::at(1_000.0),
            tasks: TaskTracker::new(),
            model_cost: Arc::new(CatalogStore::bundled()),
        }
    }

    pub(super) fn options(&self) -> RuntimeOptions {
        RuntimeOptions {
            alerting: Some(Vec::new()),
            alerting_threshold_seconds: TEST_THRESHOLD,
            alert_types: DEFAULT_ALERT_TYPES.to_vec(),
            alerting_args: args(86_400, false),
            alert_type_config: BTreeMap::new(),
            alert_to_webhook_url: None,
            default_webhook_url: None,
            cache: None,
            environment: Arc::clone(&self.environment),
            client: self.client.clone(),
            clock: self.clock.handle(),
            tasks: self.tasks.clone(),
            router: None,
            model_cost: Arc::clone(&self.model_cost),
        }
    }

    pub(super) fn runtime(&self, delivery: FakeDelivery) -> AlertRuntime<FakeDelivery> {
        self.with_options(delivery, |_options| {})
    }

    pub(super) fn with_options<Adjust>(
        &self,
        delivery: FakeDelivery,
        adjust: Adjust,
    ) -> AlertRuntime<FakeDelivery>
    where
        Adjust: FnOnce(&mut RuntimeOptions),
    {
        let mut options = self.options();
        adjust(&mut options);
        AlertRuntime::with_delivery(delivery, options).expect("the runtime assembles")
    }
}
