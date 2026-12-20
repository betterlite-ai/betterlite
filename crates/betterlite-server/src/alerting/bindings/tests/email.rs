use std::io::Error as IoError;
use std::str::from_utf8;
use std::sync::{Arc, Mutex, PoisonError, Weak};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::sections::alert_settings::types::AlertType;
use betterlite_logging::alert_dispatch::destination::AlertDestination;
use betterlite_logging::budget_email::BudgetEmailError;
use betterlite_logging::budget_email::event::{EntityType, WebhookEvent, WebhookEventType};
use betterlite_logging::key_invitation_email::link::{InvitationCreator, InvitationId};
use betterlite_logging::smtp_send::SendEmailError;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::net::tcp::OwnedWriteHalf;
use tokio::task::JoinSet;

use super::super::email::{LegacyEmailDelivery, SmtpEmailSender, legacy_email};
use super::super::install;
use super::support::{alert_update, capture_logs, state_from};
use crate::alerting::runtime::email::LegacyEmailPort as _;
use crate::proxy_logging::state::values::update_values;
use crate::state::ServerState;

const SMTP_PASSWORD: &str = "smtp-password-not-for-logs";
const KEY_TOKEN: &str = "sk-test-token";

struct FakeSmtp {
    port: u16,
    transcript: Arc<Mutex<Vec<String>>>,
    _tasks: JoinSet<()>,
}

impl FakeSmtp {
    fn lines(&self) -> Vec<String> {
        self.transcript
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// B8400's fixture: a plain SMTP server on a free port that records every line it reads
async fn serve(reject_recipient: bool) -> FakeSmtp {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let transcript = Arc::new(Mutex::new(Vec::new()));
    let mut tasks = JoinSet::new();
    tasks.spawn(accept(listener, reject_recipient, Arc::clone(&transcript)));
    FakeSmtp {
        port,
        transcript,
        _tasks: tasks,
    }
}

async fn accept(
    listener: TcpListener,
    reject_recipient: bool,
    transcript: Arc<Mutex<Vec<String>>>,
) {
    while let Ok((stream, _)) = listener.accept().await {
        let (reader, mut writer) = stream.into_split();
        writer.write_all(b"220 test ESMTP\r\n").await.unwrap();
        let mut lines = BufReader::new(reader).lines();
        let mut in_data = false;
        while let Ok(Some(line)) = lines.next_line().await {
            transcript
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(line.clone());
            if !answer(&line, reject_recipient, &mut in_data, &mut writer).await {
                break;
            }
        }
    }
}

async fn answer(
    line: &str,
    reject_recipient: bool,
    in_data: &mut bool,
    writer: &mut OwnedWriteHalf,
) -> bool {
    if *in_data {
        if line == "." {
            *in_data = false;
            writer.write_all(b"250 OK\r\n").await.unwrap();
        }
        return true;
    }
    let reply: &[u8] = match line {
        "DATA" => {
            *in_data = true;
            b"354 End data\r\n"
        }
        "QUIT" => {
            writer.write_all(b"221 Bye\r\n").await.unwrap();
            return false;
        }
        _ if line.starts_with("EHLO") => b"250-test\r\n250 OK\r\n",
        _ if line.starts_with("RCPT TO") && reject_recipient => {
            b"550 5.1.1 mailbox unavailable\r\n"
        }
        _ if line.starts_with("MAIL FROM") || line.starts_with("RCPT TO") || line == "RSET" => {
            b"250 OK\r\n"
        }
        _ => b"500 Unknown command\r\n",
    };
    writer.write_all(reply).await.unwrap();
    true
}

fn smtp_environment(port: &str) -> Vec<(&'static str, String)> {
    vec![
        ("SMTP_HOST", "127.0.0.1".to_owned()),
        ("SMTP_PORT", port.to_owned()),
        ("SMTP_TLS", "False".to_owned()),
        ("SMTP_TIMEOUT", "2".to_owned()),
        ("SMTP_SENDER_EMAIL", "sender@example.com".to_owned()),
    ]
}

// A test server whose config reads the given SMTP variables, alerting to email and installed
fn mail_state(
    variables: &[(&'static str, String)],
    alerting: Vec<AlertDestination>,
) -> Arc<ServerState> {
    let borrowed: Vec<(&str, &str)> = variables
        .iter()
        .map(|(name, value)| (*name, value.as_str()))
        .collect();
    let state = state_from("", &borrowed);
    update_values(
        &state.shared.proxy_logging,
        alert_update(Some(alerting), None),
    )
    .unwrap();
    install(&state).unwrap();
    state
}

pub(super) fn key_created_event() -> WebhookEvent {
    WebhookEvent {
        event: WebhookEventType::KeyCreated,
        event_message: "key_created".to_owned(),
        event_group: EntityType::Key,
        spend: Decimal::ZERO,
        max_budget: Some(Decimal::from(10_i64)),
        soft_budget: None,
        token: Some(SecretString::from(KEY_TOKEN)),
        customer_id: None,
        user_id: Some("user-1".to_owned()),
        team_id: None,
        team_alias: None,
        organization_id: None,
        user_email: Some("alice@example.com".to_owned()),
        key_alias: None,
        projected_exceeded_date: None,
        projected_spend: None,
        alert_emails: None,
        max_budget_alert_emails: None,
    }
}

// The key event's user, sent as another tokenless user event
fn user_event(event: WebhookEventType, event_message: &str) -> WebhookEvent {
    WebhookEvent {
        event,
        event_message: event_message.to_owned(),
        event_group: EntityType::User,
        token: None,
        ..key_created_event()
    }
}

fn quoted_printable(lines: &[String]) -> String {
    let mut bytes = Vec::new();
    for line in lines {
        let (text, soft) = line
            .strip_suffix('=')
            .map_or((line.as_str(), false), |kept| (kept, true));
        let mut rest = text.as_bytes();
        while let Some((&first, tail)) = rest.split_first() {
            if first == b'=' && tail.len() >= 2 {
                bytes.push(u8::from_str_radix(from_utf8(&tail[..2]).unwrap(), 16).unwrap());
                rest = &tail[2..];
            } else {
                bytes.push(first);
                rest = tail;
            }
        }
        if !soft {
            bytes.push(b'\n');
        }
    }
    String::from_utf8(bytes).unwrap()
}

// mail-builder picks 7bit, quoted-printable or base64 for the body, so the message is read back as written
fn decoded_body(lines: &[String]) -> String {
    let data = lines.iter().position(|line| line == "DATA").unwrap();
    let message = &lines[data..][1..];
    let end = message.iter().position(|line| line == ".").unwrap();
    let blank = message.iter().position(String::is_empty).unwrap();
    let encoding = message[..blank]
        .iter()
        .find_map(|line| line.strip_prefix("Content-Transfer-Encoding: "))
        .unwrap_or("7bit");
    let body: Vec<String> = message[blank..end][1..]
        .iter()
        .map(|line| {
            line.strip_prefix('.')
                .filter(|rest| rest.starts_with('.'))
                .unwrap_or(line.as_str())
                .to_owned()
        })
        .collect();
    match encoding {
        "base64" => String::from_utf8(STANDARD.decode(body.concat()).unwrap()).unwrap(),
        "quoted-printable" => quoted_printable(&body),
        _ => body.join("\n"),
    }
}

#[tokio::test]
async fn install_sends_the_key_email_through_the_smtp_sender() {
    let server = serve(false).await;
    let state = mail_state(
        &smtp_environment(&server.port.to_string()),
        vec![AlertDestination::Email],
    );
    let (logs, _guard) = capture_logs();
    let runtime = state.shared.proxy_logging.slack_alerting();
    assert!(
        runtime
            .send_key_invitation_email(&key_created_event())
            .await
            .unwrap()
    );
    let lines = server.lines();
    assert!(
        lines
            .iter()
            .any(|line| line == "MAIL FROM:<sender@example.com>")
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "RCPT TO:<alice@example.com>")
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "Subject: LiteLLM: key_created")
    );
    let html = decoded_body(&lines);
    assert!(html.contains(KEY_TOKEN), "{html}");
    assert!(!logs.contents().contains(KEY_TOKEN));
}

#[tokio::test]
async fn the_invitation_email_follows_the_live_alerting_list() {
    let server = serve(false).await;
    let state = mail_state(
        &smtp_environment(&server.port.to_string()),
        vec![AlertDestination::Slack],
    );
    let port = legacy_email(&state);
    assert!(!port.send_key_invitation_email(&key_created_event()).await);
    assert!(server.lines().is_empty());
    let update = alert_update(
        Some(vec![AlertDestination::Slack, AlertDestination::Email]),
        None,
    );
    update_values(&state.shared.proxy_logging, update).unwrap();
    assert!(port.send_key_invitation_email(&key_created_event()).await);
    assert!(
        server
            .lines()
            .iter()
            .any(|line| line == "RCPT TO:<alice@example.com>")
    );
}

#[tokio::test]
async fn a_missing_sender_fails_before_any_connection() {
    let server = serve(false).await;
    let mut variables = smtp_environment(&server.port.to_string());
    variables.retain(|(name, _)| *name != "SMTP_SENDER_EMAIL");
    let state = mail_state(&variables, vec![AlertDestination::Email]);
    let port = legacy_email(&state);
    assert!(!port.send_key_invitation_email(&key_created_event()).await);
    let budget = port
        .send_budget_email(
            &user_event(WebhookEventType::BudgetCrossed, "budget_crossed"),
            AlertType::BudgetAlerts,
        )
        .await;
    assert!(matches!(
        budget,
        Err(BudgetEmailError::Send(SendEmailError::MissingSenderEmail))
    ));
    assert!(server.lines().is_empty());
}

#[tokio::test]
async fn an_smtp_rejection_is_logged_and_the_email_counts_as_sent() {
    let server = serve(true).await;
    let state = mail_state(
        &smtp_environment(&server.port.to_string()),
        vec![AlertDestination::Email],
    );
    let (logs, _guard) = capture_logs();
    let port = legacy_email(&state);
    assert!(port.send_key_invitation_email(&key_created_event()).await);
    assert!(
        server
            .lines()
            .iter()
            .any(|line| line == "RCPT TO:<alice@example.com>")
    );
    assert!(!server.lines().iter().any(|line| line == "DATA"));
    assert!(
        logs.contents()
            .contains("An error occurred while sending the email:")
    );
}

#[tokio::test]
async fn a_budget_email_reaches_the_smtp_fixture() {
    let server = serve(false).await;
    let state = mail_state(
        &smtp_environment(&server.port.to_string()),
        vec![AlertDestination::Email],
    );
    let port = legacy_email(&state);
    port.send_budget_email(
        &user_event(WebhookEventType::BudgetCrossed, "budget_crossed"),
        AlertType::BudgetAlerts,
    )
    .await
    .unwrap();
    let lines = server.lines();
    assert!(
        lines
            .iter()
            .any(|line| line == "RCPT TO:<alice@example.com>")
    );
    assert!(
        lines
            .iter()
            .any(|line| line == "Subject: LiteLLM: budget_crossed")
    );
}

#[tokio::test]
async fn smtp_secrets_stay_out_of_logs_and_debug() {
    let server = serve(false).await;
    let mut variables = smtp_environment(&server.port.to_string());
    variables.push(("SMTP_USERNAME", "mailer".to_owned()));
    variables.push(("SMTP_PASSWORD", SMTP_PASSWORD.to_owned()));
    let state = mail_state(&variables, vec![AlertDestination::Email]);
    let (logs, _guard) = capture_logs();
    let port = legacy_email(&state);
    assert!(port.send_key_invitation_email(&key_created_event()).await);
    let sender = SmtpEmailSender {
        settings: state.config.sections.smtp_transport.clone(),
    };
    let debug = format!("{sender:?}");
    assert!(debug.contains("sender@example.com"), "{debug}");
    assert!(!debug.contains(SMTP_PASSWORD));
    let logged = logs.contents();
    assert!(!logged.contains(SMTP_PASSWORD), "{logged}");
    assert!(!logged.contains(KEY_TOKEN), "{logged}");
    assert!(
        !server
            .lines()
            .iter()
            .any(|line| line.contains(SMTP_PASSWORD))
    );
}

#[derive(Default)]
struct RecordingCreator {
    calls: Mutex<Vec<String>>,
}

#[async_trait]
impl InvitationCreator for RecordingCreator {
    type Error = IoError;

    async fn create_for_user(&self, user_id: &str) -> Result<InvitationId, IoError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(user_id.to_owned());
        Ok(InvitationId("inv-created".to_owned()))
    }
}

#[tokio::test]
async fn without_a_database_the_invitation_links_to_the_base_url() {
    let server = serve(false).await;
    let state = mail_state(
        &smtp_environment(&server.port.to_string()),
        vec![AlertDestination::Email],
    );
    let creator = RecordingCreator::default();
    let delivery = LegacyEmailDelivery {
        runtime: Arc::downgrade(&state.shared.proxy_logging.slack_alerting()),
        environment: state.shared.environment.clone(),
        sender: SmtpEmailSender {
            settings: state.config.sections.smtp_transport.clone(),
        },
        database: None,
        invitations: creator,
    };
    assert!(
        delivery
            .send_key_invitation_email(&user_event(
                WebhookEventType::InternalUserCreated,
                "internal_user_created"
            ))
            .await
    );
    let html = decoded_body(&server.lines());
    assert!(
        html.contains("href=\"http:&#x2f;&#x2f;0.0.0.0:4000\""),
        "{html}"
    );
    assert!(
        delivery
            .invitations
            .calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    );
}

#[tokio::test]
async fn a_dropped_runtime_reads_as_no_alerting() {
    let server = serve(false).await;
    let state = mail_state(
        &smtp_environment(&server.port.to_string()),
        vec![AlertDestination::Email],
    );
    let delivery = LegacyEmailDelivery {
        runtime: Weak::new(),
        environment: state.shared.environment.clone(),
        sender: SmtpEmailSender {
            settings: state.config.sections.smtp_transport.clone(),
        },
        database: None,
        invitations: RecordingCreator::default(),
    };
    assert!(
        !delivery
            .send_key_invitation_email(&key_created_event())
            .await
    );
    assert!(server.lines().is_empty());
}
