use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::repository::TeamQueryError;
use betterlite_db::team_rows::team::TeamBase;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::{caller_through_key_stage, master_caller};
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::team_logging_controls::access::NoOrgRoles;
use tower::ServiceExt as _;

use crate::memory_records::access::TeamRows;
use crate::memory_records::filter::MemoryWhere;
use crate::memory_records::models::MemoryRow;
use crate::memory_records::store::{MemoryLookupError, MemoryRows};
use crate::memory_routes::memory_routes;
use crate::memory_routes::state::{MemoryDatabase, MemoryRouteState};
use crate::memory_routes::table::{MemoryChanges, MemoryPage, MemoryTable, NewMemory};

// what a scripted write answers
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Write {
    Succeeds,
    Duplicate,
    Fails,
    Missing,
}

// every call the routes made, in order
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Call {
    Lookup(MemoryWhere),
    Create(NewMemory),
    Count(Option<MemoryWhere>),
    Page(Option<MemoryWhere>, MemoryPage),
    Update(String, MemoryChanges),
    Delete(String),
    Team(String),
}

pub(super) struct FakeTable {
    pub(super) lookups: Mutex<VecDeque<Option<MemoryRow>>>,
    pub(super) reads_fail: bool,
    pub(super) listed: Vec<MemoryRow>,
    pub(super) create: Write,
    pub(super) update: Write,
    pub(super) delete: Write,
    pub(super) team: Option<TeamBase<String>>,
    pub(super) calls: Mutex<Vec<Call>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn failure() -> TableError {
    TableError::Database(DbError::NoDbConnected)
}

impl FakeTable {
    pub(super) fn seen(rows: Vec<Option<MemoryRow>>) -> Self {
        Self {
            lookups: Mutex::new(VecDeque::from(rows)),
            reads_fail: false,
            listed: Vec::new(),
            create: Write::Succeeds,
            update: Write::Succeeds,
            delete: Write::Succeeds,
            team: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }

    fn record(&self, call: Call) {
        lock(&self.calls).push(call);
    }

    fn written(&self, answer: Write, row: MemoryRow) -> Result<Option<MemoryRow>, TableError> {
        match answer {
            Write::Succeeds => Ok(Some(row)),
            Write::Missing => Ok(None),
            Write::Duplicate => Err(TableError::Publish {
                message: "Unique constraint failed on the fields: (`key`)".to_owned(),
            }),
            Write::Fails => Err(failure()),
        }
    }
}

pub(super) fn row(
    memory_id: &str,
    key: &str,
    user_id: Option<&str>,
    team_id: Option<&str>,
) -> MemoryRow {
    MemoryRow {
        memory_id: memory_id.to_owned(),
        key: key.to_owned(),
        value: "stored".to_owned(),
        metadata: None,
        user_id: user_id.map(str::to_owned),
        team_id: team_id.map(str::to_owned),
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

#[async_trait]
impl MemoryRows for FakeTable {
    async fn newest_memory_row(
        &self,
        filter: &MemoryWhere,
    ) -> Result<Option<MemoryRow>, MemoryLookupError> {
        self.record(Call::Lookup(filter.clone()));
        if self.reads_fail {
            return Err(MemoryLookupError::Rows(failure()));
        }
        Ok(lock(&self.lookups).pop_front().flatten())
    }
}

#[async_trait]
impl MemoryTable for FakeTable {
    async fn create(&self, new: &NewMemory) -> Result<MemoryRow, TableError> {
        self.record(Call::Create(new.clone()));
        let mut created = row(
            "mem-new",
            &new.key,
            new.user_id.as_deref(),
            new.team_id.as_deref(),
        );
        new.value.clone_into(&mut created.value);
        self.written(self.create, created)?
            .ok_or(TableError::MissingRow)
    }

    async fn count(&self, filter: Option<&MemoryWhere>) -> Result<i64, TableError> {
        self.record(Call::Count(filter.cloned()));
        if self.reads_fail {
            return Err(failure());
        }
        i64::try_from(self.listed.len()).map_err(|source| TableError::RowCount { source })
    }

    async fn find_page(
        &self,
        filter: Option<&MemoryWhere>,
        page: MemoryPage,
    ) -> Result<Vec<MemoryRow>, TableError> {
        self.record(Call::Page(filter.cloned(), page));
        Ok(self.listed.clone())
    }

    async fn update(
        &self,
        memory_id: &str,
        changes: &MemoryChanges,
    ) -> Result<Option<MemoryRow>, TableError> {
        self.record(Call::Update(memory_id.to_owned(), changes.clone()));
        let mut updated = row(memory_id, "updated", None, None);
        updated.value = changes.value.clone().unwrap_or_default();
        self.written(self.update, updated)
    }

    async fn delete(&self, memory_id: &str) -> Result<Option<MemoryRow>, TableError> {
        self.record(Call::Delete(memory_id.to_owned()));
        self.written(self.delete, row(memory_id, "deleted", None, None))
    }
}

#[async_trait]
impl TeamRows for FakeTable {
    async fn find_team(&self, team_id: &str) -> Result<Option<TeamBase<String>>, TeamQueryError> {
        self.record(Call::Team(team_id.to_owned()));
        Ok(self.team.clone())
    }
}

pub(super) fn routes_over<Table>(table: &Arc<Table>) -> Router
where
    Table: MemoryTable + TeamRows + 'static,
{
    let rows: Arc<dyn MemoryTable> = Arc::<Table>::clone(table);
    let teams: Arc<dyn TeamRows> = Arc::<Table>::clone(table);
    memory_routes(MemoryRouteState {
        database: Some(MemoryDatabase {
            rows,
            teams,
            access: TeamAccess {
                org_roles: Arc::new(NoOrgRoles),
            },
        }),
    })
}

pub(super) fn without_database() -> Router {
    memory_routes(MemoryRouteState { database: None })
}

pub(super) fn admin() -> Option<AuthContext> {
    Some(master_caller())
}

// an internal user on a team key, an admin of no team
pub(super) fn member(user_id: &str, team_id: &str) -> Option<AuthContext> {
    Some(caller_through_key_stage(&format!(
        r#"{{"user_id":"{user_id}","team_id":"{team_id}","user_role":"internal_user"}}"#
    )))
}

pub(super) async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    body: &str,
    who: Option<AuthContext>,
) -> (StatusCode, String) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json");
    if let Some(context) = who {
        builder = builder.extension(context);
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}
