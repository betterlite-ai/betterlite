use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType, Role};
use betterlite_db::encryption_scan::report::{
    LocationCounts, LocationReport, MigrationReport, MigrationReportProjection,
};
use betterlite_server_base::auth_context::AuthContext;
use serde::Deserialize;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use crate::master_key_rotation::service::MigrationService;

pub(super) fn caller(roles: &[Role], user_id: Option<&str>) -> AuthContext {
    let user = user_id.map(|id| UserIdentity {
        id: id.to_owned(),
        external_id: None,
        user_name: None,
        email: None,
        display_name: None,
    });
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "test-caller".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: roles.to_vec(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

pub(super) fn admin() -> AuthContext {
    caller(&[Role::PlatformAdmin], Some("admin-1"))
}

pub(super) fn admin_without_user() -> AuthContext {
    caller(&[Role::PlatformAdmin], None)
}

pub(super) fn viewer() -> AuthContext {
    caller(&[Role::PlatformViewer], Some("viewer-1"))
}

pub(super) fn team_admin() -> AuthContext {
    caller(&[Role::TeamAdmin], Some("team-admin-1"))
}

pub(super) fn org_admin() -> AuthContext {
    caller(&[Role::OrgAdmin], Some("org-admin-1"))
}

pub(super) fn ordinary() -> AuthContext {
    caller(&[Role::TeamMember], Some("user-1"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub(super) enum TestError {
    #[error("general_settings.encryption_algorithm is not aes-256-gcm")]
    AlgorithmGate,
    #[error("no salt key is configured")]
    MissingKey,
}

#[derive(Clone)]
pub(super) enum Answer {
    Report(MigrationReport),
    Failure(TestError),
}

impl Answer {
    fn result(self) -> Result<MigrationReport, TestError> {
        match self {
            Self::Report(report) => Ok(report),
            Self::Failure(error) => Err(error),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Call {
    Migrate {
        dry_run: bool,
        actor: Option<String>,
    },
    Check,
}

pub(super) struct FakeService {
    answers: Mutex<Vec<Answer>>,
    calls: Mutex<Vec<Call>>,
}

impl FakeService {
    pub(super) fn new(answers: Vec<Answer>) -> Self {
        Self {
            answers: Mutex::new(answers),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn calls(&self) -> Vec<Call> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    // one answer repeats; a list is consumed in order
    fn next_answer(&self) -> Answer {
        let mut answers = self.answers.lock().unwrap_or_else(PoisonError::into_inner);
        if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers
                .first()
                .expect("the fake service has an answer")
                .clone()
        }
    }

    fn record(&self, call: Call) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(call);
    }
}

impl MigrationService for FakeService {
    type Error = TestError;

    fn migrate(
        &self,
        dry_run: bool,
        actor: Option<&str>,
        _tasks: &TaskTracker,
    ) -> impl Future<Output = Result<MigrationReport, TestError>> + Send {
        self.record(Call::Migrate {
            dry_run,
            actor: actor.map(str::to_owned),
        });
        ready(self.next_answer().result())
    }

    fn check(
        &self,
        _tasks: &TaskTracker,
    ) -> impl Future<Output = Result<MigrationReport, TestError>> + Send {
        self.record(Call::Check);
        ready(self.next_answer().result())
    }
}

pub(super) fn zero_counts() -> LocationCounts {
    LocationCounts {
        scanned: 0,
        migrated: 0,
        already_v2: 0,
        plaintext: 0,
        undecryptable: 0,
        legacy: 0,
    }
}

pub(super) fn report(location: &str, counts: &LocationCounts) -> MigrationReport {
    MigrationReport {
        locations: vec![LocationReport {
            location: location.to_owned(),
            scanned: counts.scanned,
            migrated: counts.migrated,
            already_v2: counts.already_v2,
            plaintext: counts.plaintext,
            undecryptable: counts.undecryptable,
            legacy: counts.legacy,
        }],
    }
}

pub(super) fn healthy() -> Answer {
    Answer::Report(report("credentials", &zero_counts()))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MigrateBody {
    pub status: String,
    pub dry_run: bool,
    pub report: MigrationReportProjection,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CheckBody {
    pub status: String,
    pub report: MigrationReportProjection,
}

pub(super) async fn call(
    router: Router,
    method: Method,
    uri: &str,
    caller: Option<AuthContext>,
    body: &str,
) -> (StatusCode, String) {
    let mut request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    request.extensions_mut().insert(TaskTracker::new());
    if let Some(context) = caller {
        request.extensions_mut().insert(context);
    }
    let response = router.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}
