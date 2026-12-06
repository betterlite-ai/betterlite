use std::cmp::Reverse;
use std::future::{Future, ready};
use std::sync::{Arc, Mutex, MutexGuard};

use crate::access_group_read::database::AccessGroupReadDatabase;
use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::records::{AccessGroupRecord, TeamRecord};
use crate::access_group_read::protocols::tables::TeamWhere;
use crate::access_group_read::types::{AccessGroupCreateRequest, AccessGroupUpdateRequest};

use crate::access_group_write::database::AccessGroupWriteDatabase;
use crate::access_group_write::error::{AccessGroupWriteError, map_unique_conflict};
use crate::access_group_write::pipeline;

use super::session::{FakeSession, lock_state};
use super::session_reads::team_matches;
use super::snapshot::FakeSnapshot;
use super::state::{FakeScript, FakeState, PostCommitStep};

// The fixtures' whole command path: a snapshot rollback for the transaction stage and a journal for the effects after it
#[derive(Clone)]
pub struct FakeDatabase {
    state: Arc<Mutex<FakeState>>,
    journal: Arc<Mutex<Vec<String>>>,
    script: FakeScript,
}

impl FakeDatabase {
    #[must_use]
    pub fn new(state: FakeState) -> Self {
        Self::with_script(state, FakeScript::default())
    }

    #[must_use]
    pub fn with_script(state: FakeState, script: FakeScript) -> Self {
        Self {
            state: Arc::new(Mutex::new(state)),
            journal: Arc::new(Mutex::new(Vec::new())),
            script,
        }
    }

    #[must_use]
    pub fn snapshot(&self) -> FakeSnapshot {
        FakeSnapshot::capture(&self.state_snapshot())
    }

    #[must_use]
    pub fn journal(&self) -> Vec<String> {
        self.lock_journal().clone()
    }

    #[must_use]
    pub fn state_snapshot(&self) -> FakeState {
        lock_state(&self.state).clone()
    }

    fn restore(&self, snapshot: FakeState) {
        *lock_state(&self.state) = snapshot;
    }

    fn lock_journal(&self) -> MutexGuard<'_, Vec<String>> {
        match self.journal.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn post_commit(&self, step: PostCommitStep, label: &str) -> Result<(), AccessGroupWriteError> {
        self.lock_journal().push(label.to_owned());
        if self.script.fail_post_commit == Some(step) {
            return Err(AccessGroupWriteError::internal(format!("{label} failed")));
        }
        Ok(())
    }
}

impl AccessGroupWriteDatabase for FakeDatabase {
    async fn create(
        &self,
        request: &AccessGroupCreateRequest,
        actor: Option<String>,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        let snapshot = self.state_snapshot();
        let created = {
            let session = FakeSession {
                state: &self.state,
                script: &self.script,
            };
            pipeline::create(&session, request, actor).await
        };
        let record = match created {
            Ok(record) => record,
            Err(error) => {
                self.restore(snapshot);
                return Err(map_unique_conflict(error, &request.access_group_name));
            }
        };
        self.post_commit(PostCommitStep::CacheGroup, "cache_group")?;
        self.post_commit(PostCommitStep::TeamsAdd, "team_caches:add")?;
        self.post_commit(PostCommitStep::KeysAdd, "key_caches:add")?;
        Ok(record)
    }

    async fn update(
        &self,
        access_group_id: &str,
        request: &AccessGroupUpdateRequest,
        actor: Option<String>,
    ) -> Result<AccessGroupRecord, AccessGroupWriteError> {
        let snapshot = self.state_snapshot();
        let updated = {
            let session = FakeSession {
                state: &self.state,
                script: &self.script,
            };
            pipeline::update(&session, access_group_id, request, actor).await
        };
        let outcome = match updated {
            Ok(outcome) => outcome,
            Err(error) => {
                self.restore(snapshot);
                let name = request.access_group_name.clone().unwrap_or_default();
                return Err(map_unique_conflict(error, &name));
            }
        };
        self.post_commit(PostCommitStep::CacheGroup, "cache_group")?;
        self.post_commit(PostCommitStep::TeamsAdd, "team_caches:add")?;
        self.post_commit(PostCommitStep::TeamsRemove, "team_caches:remove")?;
        self.post_commit(PostCommitStep::KeysAdd, "key_caches:add")?;
        self.post_commit(PostCommitStep::KeysRemove, "key_caches:remove")?;
        Ok(outcome.record)
    }

    async fn delete(&self, access_group_id: &str) -> Result<(), AccessGroupWriteError> {
        let snapshot = self.state_snapshot();
        let deleted = {
            let session = FakeSession {
                state: &self.state,
                script: &self.script,
            };
            pipeline::delete(&session, access_group_id).await
        };
        if let Err(error) = deleted {
            self.restore(snapshot);
            return Err(error);
        }
        self.post_commit(PostCommitStep::Invalidate, "invalidate_group")?;
        self.post_commit(PostCommitStep::Registry, "registry_detach")?;
        self.post_commit(PostCommitStep::TeamsRemove, "team_caches:remove")?;
        self.post_commit(PostCommitStep::KeysRemove, "key_caches:remove")?;
        Ok(())
    }
}

impl AccessGroupReadDatabase for FakeDatabase {
    fn list_newest_first(
        &self,
    ) -> impl Future<Output = Result<Vec<AccessGroupRecord>, AccessGroupStoreError>> + Send {
        let mut groups = self.state_snapshot().groups;
        groups.sort_by_key(|group| Reverse(group.created_at));
        ready(Ok(groups))
    }

    fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupStoreError>> + Send {
        let state = self.state_snapshot();
        let found = state
            .groups
            .iter()
            .find(|group| group.access_group_id == access_group_id)
            .cloned();
        ready(Ok(found))
    }

    fn find_teams(
        &self,
        filter: &TeamWhere,
    ) -> impl Future<Output = Result<Vec<TeamRecord>, AccessGroupStoreError>> + Send {
        let state = self.state_snapshot();
        let found = state
            .teams
            .iter()
            .filter(|team| team_matches(team, filter))
            .cloned()
            .collect();
        ready(Ok(found))
    }
}
