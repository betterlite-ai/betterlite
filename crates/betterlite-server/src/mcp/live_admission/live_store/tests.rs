#![cfg(test)]
use super::super::KeyReadFailure;
use super::map_key_failure;
use betterlite_auth::auth_key_lookup::error::KeyLookupError;
use betterlite_db::combined_key_read::error::{DatabaseFailure, KeyReadError};
use betterlite_db::database_availability::message::TRANSIENT_MESSAGE;
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::postgres_store::diagnostics::DriverError;
use rstest::rstest;
use std::future::pending;
use std::io::Error as IoError;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

use super::super::tests::fault;
#[rstest]
#[case::missing(KeyLookupError::MissingKey { key: "hash".to_owned() })]
#[case::token(KeyLookupError::Read(KeyReadError::MissingToken))]
fn refused(#[case] error: KeyLookupError) {
    assert!(matches!(map_key_failure(error), KeyReadFailure::Refused));
}
#[rstest]
#[case::direct(false)]
#[case::wrapped(true)]
fn outage_chain(#[case] wrapped: bool) {
    let cause = fault(ErrorType::Connect, None);
    let error = if wrapped {
        fault(ErrorType::Other, Some(Box::new(cause)))
    } else {
        cause
    };
    assert!(
        matches!(map_key_failure(KeyLookupError::Lookup(DbLookupError::Database(error))), KeyReadFailure::DatabaseUnavailable { message } if message == TRANSIENT_MESSAGE)
    );
}
#[test]
fn reported_permanent_outage() {
    let error = KeyLookupError::Read(KeyReadError::Database(DatabaseFailure::Reported(fault(
        ErrorType::Prisma,
        None,
    ))));
    assert!(
        matches!(map_key_failure(error), KeyReadFailure::DatabaseUnavailable { message } if message.contains("not a transient outage"))
    );
}
#[rstest]
#[case::ordinary(KeyLookupError::NotAnObject)]
#[case::database(KeyLookupError::Lookup(DbLookupError::Database(fault(ErrorType::Other, None))))]
fn other_preserves_error(#[case] error: KeyLookupError) {
    let expected = error.to_string();
    assert!(
        matches!(map_key_failure(error), KeyReadFailure::Other(original) if original.to_string() == expected)
    );
}

mod adapters;

#[derive(Debug, thiserror::Error)]
#[error("wrapped")]
struct Wrapped(#[source] IoError);

#[test]
fn outage_through_a_non_database_wrapper() {
    assert_eq!(
        super::outage_message(&Wrapped(IoError::other("socket"))),
        Some(TRANSIENT_MESSAGE.to_owned())
    );
    assert!(
        super::outage_message(&fault(ErrorType::Prisma, None))
            .unwrap()
            .contains("not a transient outage")
    );
}

#[tokio::test]
async fn cancelled_lookup_is_not_an_outage() {
    let mut tasks = JoinSet::new();
    tasks.spawn(pending::<()>());
    tasks.abort_all();
    let failure = tasks.join_next().await.unwrap().unwrap_err();
    assert!(matches!(
        map_key_failure(KeyLookupError::Lookup(DbLookupError::Task(failure))),
        KeyReadFailure::Other(_)
    ));
}

#[tokio::test]
async fn native_connection_failure_is_an_outage() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    let mut config = tokio_postgres::Config::new();
    config
        .host("127.0.0.1")
        .port(address.port())
        .user("test")
        .connect_timeout(Duration::from_secs(1));
    let Err(driver) = config.connect(tokio_postgres::NoTls).await else {
        panic!("the closed port cannot accept a connection");
    };
    let error = KeyLookupError::Read(KeyReadError::Database(DatabaseFailure::Driver(Arc::new(
        DriverError { driver },
    ))));
    assert!(
        matches!(map_key_failure(error), KeyReadFailure::DatabaseUnavailable { message } if message == TRANSIENT_MESSAGE)
    );
}

#[rstest]
#[case::unavailable("08006", true)]
#[case::ordinary("42601", false)]
#[tokio::test]
async fn native_sqlstate(#[case] code: &'static str, #[case] unavailable: bool) {
    let (listener, config) = mock_postgres().await;
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut socket = startup(listener).await;
        let fields = format!("SFATAL\0C{code}\0Mfixture\0\0");
        socket.write_all(b"E").await.unwrap();
        socket
            .write_u32(u32::try_from(fields.len()).unwrap().checked_add(4).unwrap())
            .await
            .unwrap();
        socket.write_all(fields.as_bytes()).await.unwrap();
    });
    let Err(driver) = config.connect(tokio_postgres::NoTls).await else {
        panic!("the mock rejected startup");
    };
    tasks.join_next().await.unwrap().unwrap();
    assert_eq!(
        super::driver_outage(&driver),
        unavailable.then(|| TRANSIENT_MESSAGE.to_owned())
    );
}

#[tokio::test]
async fn native_closed_connection() {
    let (listener, config) = mock_postgres().await;
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        let mut socket = startup(listener).await;
        socket
            .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
            .await
            .unwrap();
    });
    let (client, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    drop(connection);
    tasks.join_next().await.unwrap().unwrap();
    let driver = client.simple_query("select 1").await.unwrap_err();
    assert!(driver.is_closed());
    assert_eq!(
        super::driver_outage(&driver),
        Some(TRANSIENT_MESSAGE.to_owned())
    );
}

use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio_postgres::config::SslMode;

async fn mock_postgres() -> (TcpListener, tokio_postgres::Config) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = tokio_postgres::Config::new();
    config
        .host("127.0.0.1")
        .port(listener.local_addr().unwrap().port())
        .user("test")
        .ssl_mode(SslMode::Disable)
        .connect_timeout(Duration::from_secs(2));
    (listener, config)
}
async fn startup(listener: TcpListener) -> TcpStream {
    let (mut socket, _) = listener.accept().await.unwrap();
    let size = socket.read_u32().await.unwrap().checked_sub(4).unwrap();
    let mut bytes = vec![0_u8; usize::try_from(size).unwrap()];
    socket.read_exact(&mut bytes).await.unwrap();
    socket
}

#[derive(Debug, thiserror::Error)]
enum Link {
    #[error("end")]
    End(#[source] IoError),
    #[error("wrapper")]
    Next(#[source] Box<Link>),
}
#[rstest]
#[case::inside(18_usize, true)]
#[case::outside(19_usize, false)]
fn outage_chain_depth(#[case] wrappers: usize, #[case] detected: bool) {
    let mut error = Link::End(IoError::other("socket"));
    for _ in 0..wrappers {
        error = Link::Next(Box::new(error));
    }
    assert_eq!(
        super::outage_message(&error),
        detected.then(|| TRANSIENT_MESSAGE.to_owned())
    );
}
