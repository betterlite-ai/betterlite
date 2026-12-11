mod effects;
pub mod scenario;
mod warnings;

use super::error::LoginError;
use super::ports::SessionRequest;
use crate::user_update::error::UserUpdateError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum Effect {
    Email {
        email: String,
    },
    Admin {
        user_id: String,
    },
    Rehash {
        user_id: String,
    },
    Screen,
    Stamp {
        user_id: String,
        breached: bool,
        at: String,
    },
    Key {
        request: SessionRequest,
    },
    Experimental {
        user_id: String,
    },
}

pub struct Fixture {
    pub row: Option<LiteLLMUserTable>,
    pub failure: Option<String>,
    pub breached: bool,
    pub check_enabled: bool,
    pub effects: Mutex<Vec<Effect>>,
}

#[cfg_attr(test, mutants::skip)]
impl Fixture {
    fn fail(&self, name: &str) -> Result<(), LoginError> {
        if self.failure.as_deref() == Some(name) {
            return Err(LoginError::User(UserUpdateError::Plain(name.to_owned())));
        }
        Ok(())
    }

    pub fn record(&self, effect: Effect) {
        self.effects
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(effect);
    }

    #[must_use]
    pub fn response(user_id: &str) -> JsonData {
        JsonData::Object(BTreeMap::from([
            ("user_id".to_owned(), JsonData::String(user_id.to_owned())),
            ("data".to_owned(), JsonData::Object(BTreeMap::new())),
        ]))
    }
}

#[cfg_attr(test, mutants::skip)]
impl Effect {
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Email { .. } => "email",
            Self::Admin { .. } => "admin",
            Self::Rehash { .. } => "rehash",
            Self::Screen => "screen",
            Self::Stamp { .. } => "stamp",
            Self::Key { .. } => "key",
            Self::Experimental { .. } => "experimental",
        }
    }
}
