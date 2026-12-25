use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::SecretString;

use crate::zerobus::logger::ZerobusLogger;
use crate::zerobus::logger::connection::ConnectionError;
use crate::zerobus::logger::delivery::{RowIngest, same_connection};
use crate::zerobus::logger::error::InitError;

use super::support::{
    FakeIngest, as_row_ingest, connection, connection_secrets, deps, logger, params, set,
};

fn cached_logger() -> (ZerobusLogger, LiveSecrets) {
    let secrets = connection_secrets();
    let mut configured = deps(params(100, 3600, false), None);
    configured.secrets = secrets.clone();
    let logger = ZerobusLogger::new(configured).expect("the connection resolves");
    (logger, secrets)
}

#[tokio::test]
async fn zerobus_client_cache_returns_the_given_client() {
    let ingest = FakeIngest::table("main.litellm.traces");
    let given: Arc<dyn RowIngest> = as_row_ingest(&ingest);
    let logger = logger(params(100, 3600, false), Arc::clone(&given));
    let returned = logger
        .inner
        .client()
        .await
        .expect("the given client is returned");
    assert!(Arc::ptr_eq(&returned, &given));
}

#[tokio::test(flavor = "multi_thread")]
async fn zerobus_client_cache_reuses_the_client_for_the_same_connection() {
    let (logger, _secrets) = cached_logger();
    let first = logger
        .inner
        .client()
        .await
        .expect("the first client builds");
    let second = logger
        .inner
        .client()
        .await
        .expect("the cached client is returned");
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(first.connection().table_name, "main.litellm.traces");
}

#[tokio::test(flavor = "multi_thread")]
async fn zerobus_client_cache_rebuilds_when_the_table_changes() {
    let (logger, secrets) = cached_logger();
    let first = logger
        .inner
        .client()
        .await
        .expect("the first client builds");
    set(&secrets, "ZEROBUS_TABLE_NAME", "main.litellm.other").await;
    let second = logger.inner.client().await.expect("the client is rebuilt");
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(first.connection().table_name, "main.litellm.traces");
    assert_eq!(second.connection().table_name, "main.litellm.other");
}

#[tokio::test(flavor = "multi_thread")]
async fn zerobus_client_cache_rebuilds_when_the_secret_changes() {
    let (logger, secrets) = cached_logger();
    let first = logger
        .inner
        .client()
        .await
        .expect("the first client builds");
    set(&secrets, "ZEROBUS_CLIENT_SECRET", "rotated-secret").await;
    let second = logger.inner.client().await.expect("the client is rebuilt");
    assert!(!Arc::ptr_eq(&first, &second));
}

#[tokio::test(flavor = "multi_thread")]
async fn zerobus_client_cache_reports_a_missing_setting_at_init() {
    let configured = deps(params(100, 3600, false), None);
    let error = ZerobusLogger::new(configured)
        .err()
        .expect("the connection is incomplete");
    assert!(matches!(
        error,
        InitError::Connection(ConnectionError::Missing { variable, .. })
            if variable == "ZEROBUS_SERVER_ENDPOINT"
    ));
}

#[tokio::test]
async fn zerobus_client_cache_refuses_the_init_read_on_a_current_thread_runtime() {
    let mut configured = deps(params(100, 3600, false), None);
    configured.secrets = connection_secrets();
    let error = ZerobusLogger::new(configured)
        .err()
        .expect("block_in_place cannot run on a current-thread runtime");
    assert!(matches!(error, InitError::Runtime(_)));
    assert!(error.to_string().contains("multi-thread"), "{error}");
}

#[test]
fn zerobus_client_cache_refuses_the_init_read_without_a_runtime() {
    let mut configured = deps(params(100, 3600, false), None);
    configured.secrets = connection_secrets();
    let error = ZerobusLogger::new(configured)
        .err()
        .expect("no runtime runs the init read");
    assert!(matches!(error, InitError::Runtime(_)));
}

#[tokio::test(flavor = "multi_thread")]
async fn zerobus_client_cache_reports_a_setting_that_later_disappears() {
    let (logger, secrets) = cached_logger();
    set(&secrets, "ZEROBUS_TABLE_NAME", "").await;
    let error = logger
        .inner
        .client()
        .await
        .err()
        .expect("the table is missing now");
    assert!(matches!(
        error,
        ConnectionError::Missing { variable, .. } if variable == "ZEROBUS_TABLE_NAME"
    ));
}

#[test]
fn zerobus_client_cache_compares_every_connection_field() {
    let base = connection("main.litellm.traces");
    assert!(same_connection(&base, &base.clone()));

    let mut other_url = base.clone();
    other_url.workspace_url = "https://other.cloud.databricks.com".to_owned();
    assert!(!same_connection(&base, &other_url));

    let mut other_workspace = base.clone();
    other_workspace.workspace_id = "999".to_owned();
    assert!(!same_connection(&base, &other_workspace));

    let mut other_endpoint = base.clone();
    other_endpoint.server_endpoint =
        "https://999.zerobus.us-west-2.cloud.databricks.com".to_owned();
    assert!(!same_connection(&base, &other_endpoint));

    let mut other_client = base.clone();
    other_client.client_id = "other-client".to_owned();
    assert!(!same_connection(&base, &other_client));

    let mut other_secret = base.clone();
    other_secret.client_secret = SecretString::from("other-secret");
    assert!(!same_connection(&base, &other_secret));

    let mut other_table = base.clone();
    other_table.table_name = "main.litellm.other".to_owned();
    assert!(!same_connection(&base, &other_table));

    let same = connection("main.litellm.traces");
    assert!(same_connection(&base, &same));
}
