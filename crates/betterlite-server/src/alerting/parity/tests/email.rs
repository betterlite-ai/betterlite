use std::io::{Result as IoResult, Write};
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{Method, StatusCode};
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_models::key_digest::hashing::hash_token;
use tokio::net::TcpListener;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt::MakeWriter;

use super::served::{MASTER_KEY, Served, send, served};
use super::smtp::{Mailbox, unfolded};
use crate::proxy_logging::state::ProxyLoggingUpdate;
use crate::proxy_logging::state::values::update_values;

const EMAIL_ONLY: &str = "general_settings:\n  master_key: sk-parity-master\n  alerting: [email]\n";
const RECEIVER: &str = "receiver@parity.test";
const SENDER: &str = "sender@parity.test";
const LOGO: &str = "https://brand.parity.test/assets/logo.png";
const EMAIL_SENT: &str = "Mock Email Alert sent, verify Email Alert Received";

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, bytes: &[u8]) -> IoResult<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> IoResult<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for Logs {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

// the SMTP transport B8400 reads from the config, pointed at a local port, with a custom logo and no license
async fn email_server(port: u16) -> Served {
    let smtp_port = port.to_string();
    let served = served(
        EMAIL_ONLY,
        &[
            ("SMTP_HOST", "127.0.0.1"),
            ("SMTP_PORT", smtp_port.as_str()),
            ("SMTP_TLS", "False"),
            ("SMTP_TIMEOUT", "2"),
            ("SMTP_SENDER_EMAIL", SENDER),
            ("SMTP_SENDER_LOGO", LOGO),
            ("TEST_EMAIL_ADDRESS", RECEIVER),
        ],
    )
    .await;
    let update = ProxyLoggingUpdate {
        alerting: Some(vec![AlertDestination::Email]),
        alerting_threshold: None,
        alert_types: None,
        alerting_args: None,
        alert_to_webhook_url: None,
        alert_type_config: None,
        redis_cache: None,
    };
    update_values(&served.state.shared.proxy_logging, update).unwrap();
    served
}

#[tokio::test]
async fn the_mounted_email_probe_sends_the_branded_key_email() {
    let mailbox = Mailbox::open().await;
    let served = email_server(mailbox.port).await;
    let answer = send(&served, Method::GET, "/health/services?service=email", "").await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(answer.text.contains(EMAIL_SENT), "{}", answer.text);
    let lines = mailbox.finish().await;
    assert!(
        lines.contains(&format!("MAIL FROM:<{SENDER}>")),
        "{lines:?}"
    );
    assert!(
        lines.contains(&format!("RCPT TO:<{RECEIVER}>")),
        "{lines:?}"
    );
    let message = unfolded(&lines);
    assert!(message.contains(LOGO), "{message}");
}

// the SMTP port refuses the connection, the route still answers success and no log line carries the caller's key
#[tokio::test]
async fn an_unreachable_smtp_server_keeps_the_success_answer_and_the_key_out_of_logs() {
    let closed = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let served = email_server(port).await;
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::TRACE)
        .with_writer(logs.clone())
        .finish();
    let answer = {
        let _guard = set_default(subscriber);
        send(&served, Method::GET, "/health/services?service=email", "").await
    };
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.text);
    assert!(answer.text.contains(EMAIL_SENT), "{}", answer.text);
    let logged = String::from_utf8(
        logs.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    )
    .unwrap();
    assert!(
        logged.contains("An error occurred while sending the email:"),
        "{logged}"
    );
    assert!(!logged.contains(&hash_token(MASTER_KEY)), "{logged}");
    assert!(!logged.contains(MASTER_KEY), "{logged}");
    assert!(!answer.text.contains(&hash_token(MASTER_KEY)));
}
