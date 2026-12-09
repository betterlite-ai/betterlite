#![cfg(test)]

mod database;

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use betterlite_db::postgres_store::errors::DbError;

use super::delete_rows_referencing_user;
use super::error::{ScimCleanupError, ScimReferenceError};
use super::ports::ScimUserReferences;

#[derive(Clone, Default)]
struct EventLog {
    entries: Arc<Mutex<Vec<String>>>,
}

impl EventLog {
    fn push(&self, entry: String) {
        lock(&self.entries).push(entry);
    }

    fn events(&self) -> Vec<String> {
        lock(&self.entries).clone()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

struct FakeReferences {
    log: EventLog,
    fail_at: Option<String>,
}

impl FakeReferences {
    fn step(&self, stage: &str) -> Result<(), ScimReferenceError> {
        self.log.push(String::from(stage));
        if self.fail_at.as_deref() == Some(stage) {
            return Err(ScimReferenceError::Session(DbError::NoDbConnected));
        }
        Ok(())
    }

    fn recording() -> Self {
        Self {
            log: EventLog::default(),
            fail_at: None,
        }
    }

    fn failing_at(stage: &str) -> Self {
        Self {
            log: EventLog::default(),
            fail_at: Some(String::from(stage)),
        }
    }
}

#[async_trait]
impl ScimUserReferences for FakeReferences {
    async fn delete_invitations(&self, _user_id: &str) -> Result<(), ScimReferenceError> {
        self.step("invitations")
    }

    async fn delete_organization_memberships(
        &self,
        _user_id: &str,
    ) -> Result<(), ScimReferenceError> {
        self.step("organization_memberships")
    }

    async fn delete_team_memberships(&self, _user_id: &str) -> Result<(), ScimReferenceError> {
        self.step("team_memberships")
    }
}

#[tokio::test]
async fn rows_are_deleted_in_litellms_order() {
    let fake = FakeReferences::recording();
    delete_rows_referencing_user(&fake, "test-user-a")
        .await
        .unwrap();
    assert_eq!(
        fake.log.events(),
        vec![
            String::from("invitations"),
            String::from("organization_memberships"),
            String::from("team_memberships"),
        ]
    );
}

#[tokio::test]
async fn a_failed_invitation_delete_stops_every_later_delete() {
    let fake = FakeReferences::failing_at("invitations");
    let error = delete_rows_referencing_user(&fake, "test-user-a")
        .await
        .unwrap_err();
    assert!(matches!(error, ScimCleanupError::Invitations(_)));
    assert_eq!(fake.log.events(), vec![String::from("invitations")]);
}

#[tokio::test]
async fn a_failed_organization_delete_keeps_the_invitation_delete_and_stops_teams() {
    let fake = FakeReferences::failing_at("organization_memberships");
    let error = delete_rows_referencing_user(&fake, "test-user-a")
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ScimCleanupError::OrganizationMemberships(_)
    ));
    assert_eq!(
        fake.log.events(),
        vec![
            String::from("invitations"),
            String::from("organization_memberships"),
        ]
    );
}

#[tokio::test]
async fn a_failed_team_delete_reports_the_last_stage() {
    let fake = FakeReferences::failing_at("team_memberships");
    let error = delete_rows_referencing_user(&fake, "test-user-a")
        .await
        .unwrap_err();
    assert!(matches!(error, ScimCleanupError::TeamMemberships(_)));
    assert_eq!(
        fake.log.events(),
        vec![
            String::from("invitations"),
            String::from("organization_memberships"),
            String::from("team_memberships"),
        ]
    );
}
