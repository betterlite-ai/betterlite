use std::io::{Result as IoResult, Write};
use std::sync::{Arc, Mutex, PoisonError};

use axum::http::{Method, StatusCode};
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_test_ports::refused_port::RefusedPort;
use tracing::Level;
use tracing::subscriber::set_default;
use tracing_subscriber::fmt::MakeWriter;

use super::served::{MASTER_KEY, Served, send, served};
use super::smtp::{Mailbox, delivered};

const EMAIL_ONLY: &str = "general_settings:\n  master_key: sk-parity-master\n  alerting: [email]\n";
const RECEIVER: &str = "receiver@parity.test";
const SENDER: &str = "sender@parity.test";
const LOGO: &str = "https://brand.parity.test/assets/logo.png";
// B4023 escapes every template value with minijinja's HtmlEscape, and a mail client reads the entities back as slashes
const ESCAPED_LOGO: &str = "https:&#x2f;&#x2f;brand.parity.test&#x2f;assets&#x2f;logo.png";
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
    served(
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
    .await
}

// the messages name what failed and never print the mail, the transcript or the logs, since each carries the caller's token
#[tokio::test]
async fn the_mounted_email_probe_sends_the_branded_key_email() {
    let mailbox = Mailbox::open().await;
    let served = email_server(mailbox.port).await;
    let answer = send(&served, Method::GET, "/health/services?service=email", "").await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "the probe did not answer 200"
    );
    assert!(
        answer.text.contains(EMAIL_SENT),
        "the probe did not report the send"
    );
    let lines = mailbox.finish().await;
    assert!(
        lines.contains(&format!("MAIL FROM:<{SENDER}>")),
        "the envelope sender is not SMTP_SENDER_EMAIL"
    );
    assert!(
        lines.contains(&format!("RCPT TO:<{RECEIVER}>")),
        "the envelope recipient is not TEST_EMAIL_ADDRESS"
    );
    let mail = delivered(&lines);
    assert_eq!(mail.subject, "LiteLLM: Test Email Alert");
    assert!(
        mail.content_type.starts_with("text/html"),
        "the body is not HTML"
    );
    let logo = format!(r#"<img src="{ESCAPED_LOGO}" alt="LiteLLM Logo""#);
    assert!(
        mail.html.contains(&logo),
        "the custom logo is not the image"
    );
    let token = hash_token(MASTER_KEY);
    assert!(
        mail.html.contains(&format!("Key: <pre>{token}</pre>")),
        "the key created body does not carry the caller's token"
    );
    assert!(
        mail.html.contains(&format!(r#"api_key="{token}""#)),
        "the usage example does not carry the caller's token"
    );
    assert!(
        !mail.html.contains(MASTER_KEY),
        "the raw master key reached the email"
    );
    served.shutdown().await;
}

// the SMTP port refuses the connection, the route still answers success and no log line carries the caller's key
#[tokio::test]
async fn an_unreachable_smtp_server_keeps_the_success_answer_and_the_key_out_of_logs() {
    let refused = RefusedPort::bind().unwrap();
    let served = email_server(refused.address.port()).await;
    let logs = Logs::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(Level::TRACE)
        .with_writer(logs.clone())
        .finish();
    let answer = {
        let _guard = set_default(subscriber);
        send(&served, Method::GET, "/health/services?service=email", "").await
    };
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "the probe did not answer 200"
    );
    assert!(
        answer.text.contains(EMAIL_SENT),
        "the probe did not report the send"
    );
    let logged = String::from_utf8(
        logs.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone(),
    )
    .unwrap();
    assert!(
        logged.contains("An error occurred while sending the email:"),
        "the refused connection was not logged"
    );
    let token = hash_token(MASTER_KEY);
    assert!(!logged.contains(&token), "a log line carries the token");
    assert!(
        !logged.contains(MASTER_KEY),
        "a log line carries the master key"
    );
    assert!(
        !answer.text.contains(&token),
        "the answer carries the token"
    );
    assert!(
        !answer.text.contains(MASTER_KEY),
        "the answer carries the master key"
    );
    served.shutdown().await;
}
