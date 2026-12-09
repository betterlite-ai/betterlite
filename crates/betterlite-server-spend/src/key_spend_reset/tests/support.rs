use std::io;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::team_access::caller::TeamCaller;
use rust_decimal::Decimal;
use std::str::FromStr as _;
use tracing::subscriber::{DefaultGuard, set_default};
use tracing_subscriber::fmt::{MakeWriter, fmt};

use crate::key_spend_reset::service::ResetCall;

pub(super) fn decimal(text: &str) -> Decimal {
    Decimal::from_str(text).expect("a decimal literal")
}

pub(super) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("a JSON literal")
}

pub(super) fn proxy_admin() -> TeamCaller {
    caller(Some(UserRole::ProxyAdmin), "admin-1")
}

pub(super) fn internal_user(user_id: &str) -> TeamCaller {
    caller(Some(UserRole::InternalUser), user_id)
}

fn caller(role: Option<UserRole>, user_id: &str) -> TeamCaller {
    TeamCaller {
        user_id: Some(user_id.to_owned()),
        user_role: role,
        team_id: None,
        team_service_account: false,
    }
}

pub(super) const fn call<'call>(key: &'call str, reset_to: Decimal) -> ResetCall<'call> {
    ResetCall {
        key,
        reset_to,
        changed_by: None,
    }
}

#[derive(Clone, Default)]
struct LogBuffer(Arc<Mutex<Vec<u8>>>);

impl LogBuffer {
    pub(super) fn text(&self) -> String {
        let bytes = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        String::from_utf8(bytes).expect("the captured log is UTF-8")
    }
}

impl io::Write for LogBuffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl MakeWriter<'_> for LogBuffer {
    type Writer = Self;

    fn make_writer(&self) -> Self {
        self.clone()
    }
}

pub(super) fn capture_logs() -> (LogBuffer, DefaultGuard) {
    let buffer = LogBuffer::default();
    let subscriber = fmt()
        .with_ansi(false)
        .without_time()
        .with_target(false)
        .with_max_level(tracing::Level::WARN)
        .with_writer(buffer.clone())
        .finish();
    (buffer, set_default(subscriber))
}
