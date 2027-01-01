use axum::http::{Method, StatusCode};
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_MASTER_KEY_ALIAS;
use betterlite_models::key_digest::hashing::hash_token;
use betterlite_test_ports::refused_port::RefusedPort;
use tracing::Level;
use tracing::subscriber::set_default;

use super::served::{MASTER_KEY, Served, send, served};
use super::smtp::{Delivered, Mailbox, delivered};
use super::support::Logs;

const EMAIL_ONLY: &str = "general_settings:\n  master_key: sk-parity-master\n  alerting: [email]\n";
const RECEIVER: &str = "receiver@parity.test";
const SENDER: &str = "sender@parity.test";
const LOGO: &str = "https://brand.parity.test/assets/logo.png";
// B4023 escapes every template value with minijinja's HtmlEscape, and a mail client reads the entities back as slashes
const ESCAPED_LOGO: &str = "https:&#x2f;&#x2f;brand.parity.test&#x2f;assets&#x2f;logo.png";
const EMAIL_SENT: &str = "Mock Email Alert sent, verify Email Alert Received";
const EMAIL_PROBE: &str = "/health/services?service=email";
const SEND_FAILED: &str = "An error occurred while sending the email:";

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

// a master key caller's token is LiteLLM's alias, and the key created body shows it twice; the messages never print the mail
fn assert_branded_key_email(mail: &Delivered) {
    assert_eq!(mail.subject, "LiteLLM: Test Email Alert");
    assert!(mail.html_part, "the body is not HTML");
    let logo = format!(r#"<img src="{ESCAPED_LOGO}" alt="LiteLLM Logo""#);
    assert!(
        mail.html.contains(&logo),
        "the custom logo is not the image"
    );
    assert!(
        mail.html
            .contains(&format!("Key: <pre>{LITELLM_PROXY_MASTER_KEY_ALIAS}</pre>")),
        "the key created body does not carry the caller's token"
    );
    assert!(
        mail.html
            .contains(&format!(r#"api_key="{LITELLM_PROXY_MASTER_KEY_ALIAS}""#)),
        "the usage example does not carry the caller's token"
    );
    assert!(
        !mail.html.contains(MASTER_KEY),
        "the raw master key reached the email"
    );
    assert!(
        !mail.html.contains(&hash_token(MASTER_KEY)),
        "the master key's digest reached the email"
    );
}

// the failure line leaves out the event's token, and no line at all carries the master key or its digest
fn assert_send_failure_logged_without_secrets(logged: &str) {
    let failures: Vec<&str> = logged
        .lines()
        .filter(|line| line.contains(SEND_FAILED))
        .collect();
    assert!(
        !failures.is_empty(),
        "the refused connection was not logged"
    );
    assert!(
        failures
            .iter()
            .all(|line| !line.contains(LITELLM_PROXY_MASTER_KEY_ALIAS)),
        "the send failure carries the event's token"
    );
    assert!(
        !logged.contains(&hash_token(MASTER_KEY)),
        "a log line carries the digest"
    );
    assert!(
        !logged.contains(MASTER_KEY),
        "a log line carries the master key"
    );
}

#[tokio::test]
async fn the_mounted_email_probe_sends_the_branded_key_email() {
    let mailbox = Mailbox::open().await;
    let served = email_server(mailbox.port).await;
    let answer = send(&served, Method::GET, EMAIL_PROBE, "").await;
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
    assert_branded_key_email(&delivered(&lines));
    served.shutdown().await;
}

// the SMTP port refuses the connection, the route still answers success and neither the key nor the event's token reaches the failure
#[tokio::test]
async fn an_unreachable_smtp_server_keeps_the_success_answer_and_the_key_out_of_logs() {
    let refused = RefusedPort::bind().unwrap();
    let served = email_server(refused.address.port()).await;
    let logs = Logs::default();
    let answer = {
        let _guard = set_default(logs.subscriber(Level::TRACE));
        send(&served, Method::GET, EMAIL_PROBE, "").await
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
    assert_send_failure_logged_without_secrets(&logs.text());
    let digest = hash_token(MASTER_KEY);
    let secrets = [LITELLM_PROXY_MASTER_KEY_ALIAS, MASTER_KEY, digest.as_str()];
    assert!(
        secrets.iter().all(|secret| !answer.text.contains(secret)),
        "the answer carries the key or the token"
    );
    served.shutdown().await;
}
