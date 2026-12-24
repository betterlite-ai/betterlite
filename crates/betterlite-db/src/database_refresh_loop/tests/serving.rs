use std::sync::Arc;
use std::time::Duration;

use deadpool_postgres::Pool;
use percent_encoding::utf8_percent_encode;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::task::{JoinSet, yield_now};
use tokio::time::{sleep, timeout};
use tracing::subscriber::set_default;

use crate::database_refresh::access::RefreshTrigger;
use crate::database_refresh::handle::PoolHandle as _;
use crate::database_refresh::native::NativePoolError;
use crate::database_refresh::native_recreate::NativePoolRecreate as _;
use crate::database_refresh::replacement::ReplacementError;
use crate::database_refresh_loop::endpoint::WriterEndpoint;
use crate::database_refresh_loop::minting::TokenMinter;
use crate::database_refresh_loop::minting::{NoTokenMinter, assemble_refresh_url};
use crate::database_refresh_loop::port::RefreshError;
use crate::database_refresh_loop::tests::fixtures::fakes::{EXPIRY_100, EXPIRY_900, MINTED_900};
use crate::database_refresh_loop::tests::fixtures::fakes::{
    FakeError, lock, secret, slot_url, utc,
};
use crate::database_refresh_loop::tests::fixtures::logs::{CapturedLogs, capture_logs};
use crate::database_refresh_loop::tests::fixtures::postgres::{
    PasswordMinter, ServingSpec, close_fixture, database_fixture, database_name, fixture_pool,
    raw_password, serving_loop, session_database, writer_endpoint_from,
};
use crate::database_tokens::endpoint::parse_iam_endpoint_from_url;
use crate::database_tokens::endpoint::{IAMEndpoint, QUOTE_SET};
use crate::database_tokens::expiry::TokenAuthKind;

const EXPIRED_TOKEN: &str = "?X-Amz-Date=20231231T230000Z&X-Amz-Expires=900";

// the minter sits behind an Arc as MintedCredentials shares it, so the forwarding impl is the one that mints
fn password_spec(
    url: &SecretString,
    minted_from: &SecretString,
) -> ServingSpec<Arc<PasswordMinter>> {
    ServingSpec {
        url: url.clone(),
        token_auth: Some(TokenAuthKind::Rds),
        iam_endpoint: None,
        endpoint: writer_endpoint_from(minted_from.expose_secret()),
        minter: Arc::new(PasswordMinter {
            password: raw_password(minted_from.expose_secret()),
        }),
    }
}

struct RuntimeMinter {
    runtime: Handle,
    password: SecretString,
}

impl TokenMinter for RuntimeMinter {
    type Error = FakeError;

    const BLOCKING: bool = true;

    fn token(&self, _endpoint: &IAMEndpoint) -> Result<Option<SecretString>, Self::Error> {
        self.runtime.block_on(async {
            sleep(Duration::from_millis(10)).await;
            Ok(Some(self.password.clone()))
        })
    }
}

// the role's password is the decoded fresh token, so a minted URL logs in and the fixed clock reads it as unexpired
async fn token_role(admin: &Pool, url: &SecretString) -> String {
    let role = format!("{}_token", database_name(url));
    let client = admin.get().await.expect("an admin session");
    client
        .batch_execute(&format!("CREATE ROLE {role} LOGIN PASSWORD '{EXPIRY_900}'"))
        .await
        .expect("the token role is created");
    role
}

async fn drop_role(admin: &Pool, role: &str) {
    let client = admin.get().await.expect("an admin session");
    client
        .batch_execute(&format!("DROP ROLE {role}"))
        .await
        .expect("the token role is dropped");
}

fn role_endpoint(url: &SecretString, role: &str) -> WriterEndpoint {
    let mut endpoint = writer_endpoint_from(url.expose_secret());
    endpoint.user = Some(role.to_owned());
    endpoint
}

fn token_session_url(endpoint: &WriterEndpoint, token: &str) -> SecretString {
    let iam = endpoint.to_iam_endpoint().unwrap();
    let wire = utf8_percent_encode(token, QUOTE_SET).to_string();
    SecretString::from(format!("{}?sslmode=disable", iam.build_url(&wire)))
}

async fn wait_for_log(logs: &CapturedLogs, needle: &str) {
    while logs.count(needle) == 0 {
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn serving_refresh_moves_store_clones_to_the_minted_url() {
    let first = database_fixture().await;
    let second = database_fixture().await;
    let first_url = first.options.url.clone();
    let second_url = second.options.url.clone();
    let admin = fixture_pool(&first_url);
    let role = token_role(&admin, &first_url).await;
    let minted_endpoint = role_endpoint(&second_url, &role);
    let mut spec = password_spec(&first_url, &second_url);
    spec.endpoint = minted_endpoint.clone();
    spec.minter = Arc::new(PasswordMinter {
        password: secret(MINTED_900),
    });
    let built = serving_loop(spec);
    // inside the refresh buffer but unexpired, so a session schedules nothing and the explicit refresh mints
    let aging = token_session_url(&role_endpoint(&first_url, &role), EXPIRY_100);
    drop(built.port.url.publish(Some(aging.clone())));
    let store = built.generation.pool.store();
    assert_eq!(session_database(&store).await.0, database_name(&first_url));
    RefreshTrigger::refresh(built.port.as_ref())
        .await
        .expect("the refresh moves the pool to the minted URL");
    assert_eq!(session_database(&store).await.0, database_name(&second_url));
    assert_eq!(built.generation.pool.observe().generation, 1);
    let iam = minted_endpoint.to_iam_endpoint().unwrap();
    let minted = assemble_refresh_url(&iam, &secret(MINTED_900), Some(&aging)).unwrap();
    assert_eq!(
        slot_url(&built.port.url),
        Some(minted.expose_secret().to_owned())
    );
    assert_eq!(
        *lock(&built.generation.last_refresh_time),
        Some(utc("2024-01-01T00:00:00"))
    );
    built.generation.pool.close();
    drop_role(&admin, &role).await;
    close_fixture(first, admin).await;
    second.close_async().await.unwrap();
}

#[tokio::test]
async fn serving_refresh_keeps_sessions_when_the_minted_url_is_refused() {
    let fixture = database_fixture().await;
    let url = fixture.options.url.clone();
    let mut spec = password_spec(&url, &url);
    spec.endpoint.name = Some("betterlite_missing_database".to_owned());
    let built = serving_loop(spec);
    let store = built.generation.pool.store();
    let idle = session_database(&store).await;
    let outcome = RefreshTrigger::refresh(built.port.as_ref()).await;
    assert!(
        matches!(
            outcome,
            Err(RefreshError::Replace {
                source: ReplacementError::Connect {
                    source: NativePoolError::Open { .. }
                }
            })
        ),
        "{outcome:?}"
    );
    assert_eq!(
        slot_url(&built.port.url),
        Some(url.expose_secret().to_owned())
    );
    assert_eq!(session_database(&store).await, idle);
    assert_eq!(built.generation.pool.observe().generation, 0);
    assert_eq!(*lock(&built.generation.last_refresh_time), None);
    built.generation.pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn refresh_mints_through_spawn_blocking() {
    let fixture = database_fixture().await;
    let admin = fixture_pool(&fixture.options.url);
    let role = token_role(&admin, &fixture.options.url).await;
    let endpoint = role_endpoint(&fixture.options.url, &role);
    let iam = endpoint.to_iam_endpoint().unwrap();
    let url = token_session_url(&endpoint, EXPIRED_TOKEN);
    let built = serving_loop(ServingSpec {
        url: url.clone(),
        token_auth: Some(TokenAuthKind::Rds),
        iam_endpoint: Some(iam.clone()),
        endpoint,
        minter: RuntimeMinter {
            runtime: Handle::current(),
            password: secret(MINTED_900),
        },
    });
    RefreshTrigger::refresh(built.port.as_ref())
        .await
        .expect("a blocking signer can use the current-thread runtime handle");
    let expected = assemble_refresh_url(&iam, &secret(MINTED_900), Some(&url)).unwrap();
    assert_eq!(
        slot_url(&built.port.url),
        Some(expected.expose_secret().to_owned())
    );
    built.generation.pool.close();
    drop_role(&admin, &role).await;
    close_fixture(fixture, admin).await;
}

#[tokio::test]
async fn expired_token_schedules_a_refresh_on_a_new_session() {
    let fixture = database_fixture().await;
    let admin = fixture_pool(&fixture.options.url);
    let role = token_role(&admin, &fixture.options.url).await;
    let endpoint = role_endpoint(&fixture.options.url, &role);
    let iam = endpoint.to_iam_endpoint().unwrap();
    let built = serving_loop(ServingSpec {
        url: token_session_url(&endpoint, EXPIRY_900),
        token_auth: Some(TokenAuthKind::Rds),
        iam_endpoint: Some(iam.clone()),
        endpoint: endpoint.clone(),
        minter: PasswordMinter {
            password: secret(MINTED_900),
        },
    });
    // the pool logs in with the role's password while the slot holds a token signed an hour before the clock
    let expired = token_session_url(&endpoint, EXPIRED_TOKEN);
    drop(built.port.url.publish(Some(expired.clone())));
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    let session = built.generation.pool.session().await;
    drop(session.expect("the expired token does not block the new session"));
    timeout(
        Duration::from_secs(5),
        wait_for_log(&logs, "refreshed successfully"),
    )
    .await
    .expect("the access-triggered refresh completes");
    drop(guard);
    assert_eq!(logs.count("expired during database access"), 1);
    assert_eq!(logs.count("refreshed successfully"), 1);
    let expected = assemble_refresh_url(&iam, &secret(MINTED_900), Some(&expired)).unwrap();
    assert_eq!(
        slot_url(&built.port.url),
        Some(expected.expose_secret().to_owned())
    );
    built.generation.pool.close();
    drop_role(&admin, &role).await;
    close_fixture(fixture, admin).await;
}

#[tokio::test]
async fn serving_refresh_waits_for_the_recreate_gate() {
    let fixture = database_fixture().await;
    let url = fixture.options.url.clone();
    let built = serving_loop(password_spec(&url, &url));
    let hold = built
        .generation
        .pool
        .acquire_recreate_gate(None)
        .await
        .expect("the recreate gate is free");
    let port = Arc::clone(&built.port);
    let mut refreshing = JoinSet::new();
    refreshing.spawn(async move { RefreshTrigger::refresh(port.as_ref()).await });
    let Err(_elapsed) = timeout(Duration::from_millis(100), refreshing.join_next()).await else {
        panic!("the refresh finished while the test held the recreate gate");
    };
    assert_eq!(built.generation.pool.observe().generation, 0);
    drop(hold);
    let outcome = refreshing
        .join_next()
        .await
        .expect("the refresh stays in the set")
        .expect("the refresh does not panic");
    outcome.expect("the refresh replaces once the gate is free");
    assert_eq!(built.generation.pool.observe().generation, 1);
    built.generation.pool.close();
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn serving_recreate_mints_for_a_token_pool_and_reuses_the_url_otherwise() {
    let first = database_fixture().await;
    let second = database_fixture().await;
    let first_url = first.options.url.clone();
    let second_url = second.options.url.clone();
    let mut token_spec = password_spec(&first_url, &second_url);
    token_spec.iam_endpoint =
        Some(parse_iam_endpoint_from_url(second_url.expose_secret()).unwrap());
    token_spec.endpoint = writer_endpoint_from(first_url.expose_secret());
    let token_pool = serving_loop(token_spec);
    token_pool
        .recreate_pool()
        .await
        .expect("the token pool reopens on a freshly minted URL");
    let (token_name, _pid) = session_database(&token_pool.generation.pool.store()).await;
    assert_eq!(token_name, database_name(&second_url));
    assert_eq!(token_pool.generation.pool.observe().generation, 1);

    let mut plain_spec = password_spec(&first_url, &second_url);
    plain_spec.token_auth = None;
    let plain_pool = serving_loop(plain_spec);
    let plain_store = plain_pool.generation.pool.store();
    let (_name, before) = session_database(&plain_store).await;
    plain_pool
        .recreate_pool()
        .await
        .expect("the password pool reopens on its own URL");
    let (name, after) = session_database(&plain_store).await;
    assert_eq!(name, database_name(&first_url));
    assert_ne!(after, before);
    assert_eq!(
        slot_url(&plain_pool.port.url),
        Some(first_url.expose_secret().to_owned())
    );
    assert_eq!(plain_pool.generation.pool.observe().generation, 1);
    token_pool.generation.pool.close();
    plain_pool.generation.pool.close();
    first.close_async().await.unwrap();
    second.close_async().await.unwrap();
}

#[tokio::test]
async fn serving_recreate_fails_for_a_token_pool_without_a_fresh_token() {
    let url = secret("postgresql://betterlite:secret@unreachable.example:5432/betterlite");
    let missing_pool = serving_loop(ServingSpec {
        url: url.clone(),
        token_auth: Some(TokenAuthKind::Rds),
        iam_endpoint: None,
        endpoint: writer_endpoint_from(url.expose_secret()),
        minter: NoTokenMinter,
    });
    let error = missing_pool
        .recreate_pool()
        .await
        .expect_err("a token pool without a fresh token keeps its sessions");
    assert_eq!(
        error.to_string(),
        "Failed to generate fresh RDS IAM token for read replica"
    );
    assert_eq!(missing_pool.generation.pool.observe().generation, 0);
    assert_eq!(
        slot_url(&missing_pool.port.url),
        Some(url.expose_secret().to_owned())
    );
    missing_pool.generation.pool.close();
}

#[tokio::test]
async fn serving_loop_starts_only_for_a_token_pool() {
    let url = secret("postgresql://betterlite:secret@unreachable.example:5432/betterlite");
    let token_pool = serving_loop(password_spec(&url, &url));
    let (logs, subscriber) = capture_logs();
    let guard = set_default(subscriber);
    token_pool.start();
    yield_now().await;
    assert!(token_pool.has_task());
    token_pool.stop().await.expect("the token loop stops");
    drop(guard);
    assert!(logs.has(
        "INFO",
        "[writer] Started RDS IAM token proactive refresh background task"
    ));
    assert!(logs.has(
        "INFO",
        "[writer] Stopped RDS IAM token refresh background task"
    ));
    let mut plain_spec = password_spec(&url, &url);
    plain_spec.token_auth = None;
    let plain_pool = serving_loop(plain_spec);
    plain_pool.start();
    yield_now().await;
    assert!(!plain_pool.has_task());
    token_pool.generation.pool.close();
    plain_pool.generation.pool.close();
}
