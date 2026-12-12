use super::cache::RecordingCache;
use crate::login_routes::flow::{Flow, RequestContext, Route};
use crate::login_throttle::local::local_stores_with_limits;
use crate::login_throttle::throttle::LoginThrottle;
use crate::password_login::PasswordLogin;
use crate::password_login::admin::AdminUpdate;
use crate::password_login::fixtures::Fixture;
use crate::password_login::maintenance::Maintenance;
use crate::password_policy::hashing::{OsSalts, PasswordHasher};
use crate::sso_pkce::VerifierEntropy;
use crate::user_update::service::UpdateSettings;
use axum::body::to_bytes;
use axum::response::Response;
use betterlite_auth::auth_cache::{AuthCache, gateway_cache};
use betterlite_auth::trusted_network::request::NetworkRequest;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::Sections;
use betterlite_server_base::custom_url::CustomUrls;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

pub(super) type Local = AuthCache<DualCache<LocalMemoryOps>>;
pub(super) const CREDENTIALS: &[u8] = br#"{"username":"admin","password":"master"}"#;

pub(super) struct Harness {
    pub sections: Box<Sections>,
    pub fixture: Fixture,
    pub master: SecretString,
    pub throttle: LoginThrottle,
    pub local: Local,
    pub now: Arc<AtomicU32>,
    pub trusted: TrustedNetworkSettings,
    pub urls: CustomUrls,
}

impl Default for Harness {
    fn default() -> Self {
        let config = ConfigLoader { lookup: BTreeMap::from([
            ("DATABASE_URL".to_owned(), String::new()),
        ]) }.load("general_settings: {control_plane_url: 'https://cp.example', password_policy_check_breached_passwords: false}").unwrap();
        let now = Arc::new(AtomicU32::new(0));
        let (throttle, local) = caches(&now);
        Self {
            sections: config.sections,
            fixture: Fixture {
                row: None,
                failure: None,
                breached: false,
                check_enabled: false,
                effects: Mutex::new(Vec::new()),
            },
            master: SecretString::from("master"),
            throttle,
            local,
            now,
            trusted: TrustedNetworkSettings::default(),
            urls: CustomUrls::default(),
        }
    }
}

impl Harness {
    pub(super) async fn request(&self, route: Route, bytes: &[u8]) -> Response {
        let context = RequestContext {
            route,
            base: "http://proxy/",
            root: "",
            return_to: None,
            network: NetworkRequest {
                peer: None,
                x_forwarded_for: None,
                x_forwarded_proto: None,
                host: Some("proxy"),
                scheme: "http",
            },
        };
        self.send(context, bytes, None).await
    }

    pub(super) async fn send(
        &self,
        context: RequestContext<'_>,
        bytes: &[u8],
        redis: Option<&RecordingCache>,
    ) -> Response {
        let zones = TimeZoneDatabase::from_env();
        let hashing = PasswordHasher::new(OsSalts, 1);
        let auth = PasswordLogin {
            sections: &self.sections,
            master_key: Some(&self.master),
            sso_ready: false,
            rows: Some(&self.fixture),
            admin: AdminUpdate {
                settings: UpdateSettings {
                    config: &self.sections.user_update,
                    budget_reset: &self.sections.budget_reset,
                    now: DateTime::<Utc>::UNIX_EPOCH,
                    database: &zones,
                },
                effects: &self.fixture,
            },
            maintenance: Maintenance {
                hashing: &hashing,
                breach: &self.fixture,
                rehash_rows: Some(&self.fixture),
                clock: &|| DateTime::<Utc>::UNIX_EPOCH,
            },
            keys: &self.fixture,
            experimental: &self.fixture,
            timezone: &zones,
        };
        let flow = Flow {
            settings: &self.sections.login_return,
            trusted: &self.trusted,
            urls: &self.urls,
            redis,
            local: &self.local,
            entropy: &FixedEntropy,
        };
        flow.handle(context, bytes, &auth, &self.throttle).await
    }
}

pub(super) struct FixedEntropy;
impl VerifierEntropy for FixedEntropy {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        bytes.fill(0xAB);
        Ok(())
    }
}

pub(super) async fn body<T>(response: Response) -> T
where
    T: DeserializeOwned,
{
    let bytes = to_bytes(response.into_body(), 0x0010_0000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

pub(super) async fn assert_error(response: Response, status: u16, kind: &str, param: &str) {
    #[derive(serde::Deserialize)]
    struct Envelope {
        error: Fields,
    }
    #[derive(serde::Deserialize)]
    struct Fields {
        #[serde(rename = "type")]
        kind: String,
        param: String,
        code: String,
    }
    assert_eq!(response.status().as_u16(), status);
    let payload: Envelope = body(response).await;
    assert_eq!(payload.error.kind, kind);
    assert_eq!(payload.error.param, param);
    assert_eq!(payload.error.code, status.to_string());
}

pub(super) fn token_cookie(response: &Response) -> String {
    let cookies: Vec<_> = response
        .headers()
        .get_all("set-cookie")
        .iter()
        .map(|value| value.to_str().unwrap())
        .collect();
    cookies
        .iter()
        .find(|value| value.starts_with("token="))
        .unwrap()
        .to_string()
}

pub(super) async fn issue(harness: &Harness) -> String {
    #[derive(serde::Deserialize)]
    struct Issued {
        code: String,
        expires_in: u64,
    }
    let response = harness.request(Route::V3, CREDENTIALS).await;
    assert_eq!(response.status(), 200);
    let issued: Issued = body(response).await;
    assert_eq!(issued.expires_in, 60);
    issued.code
}

pub(super) fn exchange(code: &str) -> Vec<u8> {
    serde_json::to_vec(&BTreeMap::from([("code", code)])).unwrap()
}

pub(super) fn assert_token_cookie(cookie: &str, secure: bool) {
    let parsed = cookie::Cookie::parse(cookie).unwrap();
    assert_eq!(parsed.name(), "token");
    assert!(!parsed.value().is_empty());
    assert_eq!(parsed.path(), Some("/"));
    assert_eq!(parsed.same_site(), Some(cookie::SameSite::Lax));
    assert_eq!(parsed.secure().unwrap_or(false), secure);
    assert!(!parsed.http_only().unwrap_or(false));
    assert_eq!(parsed.max_age(), None);
    assert_eq!(parsed.expires(), None);
}

pub(super) async fn browser(
    harness: &Harness,
    destination: Option<&[u8]>,
    scheme: &str,
    redis: Option<&RecordingCache>,
) -> Response {
    let context = RequestContext {
        route: Route::Form,
        base: "http://proxy/",
        root: "",
        return_to: destination,
        network: NetworkRequest {
            peer: None,
            x_forwarded_for: None,
            x_forwarded_proto: None,
            host: Some("proxy"),
            scheme,
        },
    };
    harness
        .send(context, b"\0username=admin&password=master", redis)
        .await
}

fn caches(now: &Arc<AtomicU32>) -> (LoginThrottle, Local) {
    let clock_value = Arc::clone(now);
    let clock: Arc<dyn Fn() -> f64 + Send + Sync> =
        Arc::new(move || f64::from(clock_value.load(Ordering::SeqCst)));
    let stores = local_stores_with_limits(Arc::clone(&clock), 100, 100).unwrap();
    let memory = Arc::new(LocalMemoryOps::new(1024, Arc::clone(&clock)).unwrap());
    let throttle = LoginThrottle {
        client_ip: "fixture".to_owned(),
        source_limit: None,
        user_limit: 5,
        window_seconds: 60,
        block_seconds: 60,
        enabled: true,
        counters: stores.counters,
        blocks: stores.blocks,
        clock,
        redis: None,
    };
    let local = gateway_cache(
        Arc::clone(&memory),
        memory,
        None,
        DualCacheSettings {
            default_in_memory_ttl: None,
            default_redis_ttl: None,
            batch_cache_expiry: None,
            max_redis_batch_cache_size: 100,
            redis_delete_chunk_size: 100,
        },
        45.0_f64,
    );
    (throttle, local)
}
