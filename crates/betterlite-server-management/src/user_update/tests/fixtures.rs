use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::key_patch_fields::Row;
use crate::user_update::effects::UserSelector;
use crate::user_update::error::UserUpdateError;

mod effects;

// The effects a case can make fail; the scripted fixture records them as a set.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ScriptedFailure {
    Audit,
    Evict,
    Reread,
    Revoke,
    Spend,
}

// The permission row an upsert step was given: Fresh when the caller had none, otherwise its id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum UpsertedPermission {
    Fresh,
    Existing(String),
}

// One effect the service ran, in call order, with the arguments the tests read back.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Hash {
        prevalidated: bool,
    },
    FindFirst {
        user_id: Option<String>,
        email: Option<String>,
    },
    PrepareMetadata {
        metadata_sent: bool,
    },
    UpsertPermission {
        existing_id: Option<String>,
    },
    Update {
        user_id: String,
        values: Row,
    },
    Insert {
        values: Row,
    },
    Revoke {
        user_id: String,
    },
    Audit {
        user_id: String,
        changed_by: Option<String>,
        before_value: Option<String>,
        after_value: String,
    },
    InvalidateSpend {
        user_id: String,
    },
    Evict {
        user_id: String,
    },
    DeleteKey {
        key: String,
    },
    EmailMatches {
        email: String,
    },
    Reread {
        user_id: String,
    },
}

impl Step {
    // The effect's name, for tests that assert the call order.
    #[must_use]
    pub(crate) const fn name(&self) -> &'static str {
        match self {
            Self::Hash { .. } => "hash",
            Self::FindFirst { .. } => "find_first",
            Self::PrepareMetadata { .. } => "prepare_metadata",
            Self::UpsertPermission { .. } => "upsert_permission",
            Self::Update { .. } => "update",
            Self::Insert { .. } => "insert",
            Self::Revoke { .. } => "revoke",
            Self::Audit { .. } => "audit",
            Self::InvalidateSpend { .. } => "invalidate_spend",
            Self::Evict { .. } => "evict",
            Self::DeleteKey { .. } => "delete_key",
            Self::EmailMatches { .. } => "email_matches",
            Self::Reread { .. } => "reread",
        }
    }

    #[must_use]
    pub(crate) fn into_delete_key(self) -> Option<String> {
        if let Self::DeleteKey { key } = self {
            return Some(key);
        }
        None
    }

    #[must_use]
    pub(crate) fn into_selector(self) -> Option<(Option<String>, Option<String>)> {
        if let Self::FindFirst { user_id, email } = self {
            return Some((user_id, email));
        }
        None
    }

    #[must_use]
    pub(crate) fn into_upserted_permission(self) -> Option<UpsertedPermission> {
        if let Self::UpsertPermission { existing_id } = self {
            let upserted =
                existing_id.map_or(UpsertedPermission::Fresh, UpsertedPermission::Existing);
            return Some(upserted);
        }
        None
    }
}

// The scripted effects of one update call: every answer a case needs to steer and every step it reads.
pub(crate) struct Scripted {
    pub(crate) connected: bool,
    pub(crate) rows: Vec<LiteLLMUserTable>,
    pub(crate) second_read: Option<Vec<LiteLLMUserTable>>,
    pub(crate) reread: Option<LiteLLMUserTable>,
    pub(crate) permission_id: Option<String>,
    pub(crate) permission_error: Option<UserUpdateError>,
    pub(crate) hash_error: Option<UserUpdateError>,
    pub(crate) metadata_error: Option<UserUpdateError>,
    pub(crate) update_response: Option<JsonData>,
    pub(crate) insert_response: Option<JsonData>,
    pub(crate) failures: BTreeSet<ScriptedFailure>,
    pub(crate) failing_keys: BTreeSet<String>,
    // B894 copies the stored metadata into the patch; a case that reads patch values leaves this off.
    pub(crate) metadata_passthrough: bool,
    // Values B894's preparation leaves in the patch, so a guard downstream of it can be reached.
    pub(crate) extra_values: BTreeMap<String, JsonData>,
    pub(crate) new_user_id: String,
    pub(crate) steps: Mutex<Vec<Step>>,
}

impl Default for Scripted {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Scripted {
    #[must_use]
    fn new(connected: bool) -> Self {
        Self {
            connected,
            rows: Vec::new(),
            second_read: None,
            reread: None,
            permission_id: None,
            permission_error: None,
            hash_error: None,
            metadata_error: None,
            update_response: Some(dict_response("updated-user")),
            insert_response: Some(JsonData::Object(BTreeMap::new())),
            failures: BTreeSet::new(),
            failing_keys: BTreeSet::new(),
            metadata_passthrough: false,
            extra_values: BTreeMap::new(),
            new_user_id: String::from("00000000-0000-4000-8000-000000000001"),
            steps: Mutex::new(Vec::new()),
        }
    }

    #[must_use]
    pub(crate) fn connected() -> Self {
        Self::new(true)
    }

    #[must_use]
    pub(crate) fn steps(&self) -> Vec<Step> {
        self.steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, step: Step) {
        self.steps
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(step);
    }

    // Records the effect, then raises when the case scripted this effect to fail.
    fn effect(&self, step: Step) -> Result<(), UserUpdateError> {
        let failure = failure_for(&step);
        self.record(step);
        let Some((kind, message)) = failure else {
            return Ok(());
        };
        fail(self.failures.contains(&kind), message)
    }

    // The last write the service attempted, whichever branch produced it.
    #[must_use]
    pub(crate) fn values(&self) -> Option<Row> {
        self.steps().into_iter().rev().find_map(|step| match step {
            Step::Update { values, .. } | Step::Insert { values } => Some(values),
            Step::Hash { .. }
            | Step::FindFirst { .. }
            | Step::PrepareMetadata { .. }
            | Step::UpsertPermission { .. }
            | Step::Revoke { .. }
            | Step::Audit { .. }
            | Step::InvalidateSpend { .. }
            | Step::Evict { .. }
            | Step::DeleteKey { .. }
            | Step::EmailMatches { .. }
            | Step::Reread { .. } => None,
        })
    }

    #[must_use]
    pub(crate) fn executed(&self, name: &str) -> bool {
        self.steps().iter().any(|step| step.name() == name)
    }

    // The effect names in call order, which is what an ordering case asserts.
    #[must_use]
    pub(crate) fn order(&self) -> Vec<&'static str> {
        self.steps().iter().map(Step::name).collect()
    }

    // The cache keys the run deleted, in call order.
    #[must_use]
    pub(crate) fn deleted_keys(&self) -> Vec<String> {
        self.steps()
            .into_iter()
            .filter_map(Step::into_delete_key)
            .collect()
    }
}

// The failure each effect can be scripted to raise, and the message it reports.
const fn failure_for(step: &Step) -> Option<(ScriptedFailure, &'static str)> {
    match step {
        Step::Reread { .. } => Some((ScriptedFailure::Reread, "the reread failed")),
        Step::Revoke { .. } => Some((ScriptedFailure::Revoke, "the revocation failed")),
        Step::Audit { .. } => Some((ScriptedFailure::Audit, "the audit sink failed")),
        Step::InvalidateSpend { .. } => Some((ScriptedFailure::Spend, "the spend counter failed")),
        Step::Evict { .. } => Some((ScriptedFailure::Evict, "the eviction failed")),
        Step::Hash { .. }
        | Step::FindFirst { .. }
        | Step::PrepareMetadata { .. }
        | Step::UpsertPermission { .. }
        | Step::Update { .. }
        | Step::Insert { .. }
        | Step::DeleteKey { .. }
        | Step::EmailMatches { .. } => None,
    }
}

fn fail(failed: bool, message: &str) -> Result<(), UserUpdateError> {
    if failed {
        return Err(UserUpdateError::Plain(message.to_owned()));
    }
    Ok(())
}

fn matched<'rows>(
    selector: UserSelector<'_>,
    rows: &'rows [LiteLLMUserTable],
) -> Option<&'rows LiteLLMUserTable> {
    match selector {
        UserSelector::UserId(user_id) => rows.iter().find(|row| row.user_id == user_id),
        UserSelector::Email(email) => rows
            .iter()
            .find(|row| row.user_email.as_deref() == Some(email)),
    }
}

fn by_email(email: &str, rows: &[LiteLLMUserTable]) -> Vec<LiteLLMUserTable> {
    let mut matches = Vec::new();
    for row in rows {
        if row.user_email.as_deref() == Some(email) {
            matches.push(row.clone());
        }
    }
    matches
}

// The id-keyed dict prisma's update_data returns.
#[must_use]
pub(crate) fn dict_response(user_id: &str) -> JsonData {
    let mut response = BTreeMap::new();
    response.insert("user_id".to_owned(), JsonData::String(user_id.to_owned()));
    response.insert("data".to_owned(), JsonData::Object(BTreeMap::new()));
    JsonData::Object(response)
}
