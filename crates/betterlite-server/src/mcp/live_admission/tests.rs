#![cfg(test)]

use super::{
    AdmissionGates, AdmissionRequest, AdmittedKeyStore, GateFailure, KeyReadFailure, LiveAdmission,
    LiveAdmissionSettings,
};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_faults::{DbError, ErrorType};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use http::{HeaderMap, Method};
use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::io::Error;
use std::sync::{Mutex, PoisonError};

pub(super) struct Store {
    pub database: bool,
    pub key: UserAPIKeyAuth,
    pub failure: Option<u16>,
    pub owner: Result<Option<LiteLLMUserTable>, ()>,
    pub calls: Mutex<Vec<String>>,
}
impl AdmittedKeyStore for Store {
    type KeyFault = Error;
    type UserFault = Error;
    fn now(&self) -> DateTime<Utc> {
        "2026-01-01T00:00:00Z".parse().unwrap()
    }
    fn has_database(&self) -> bool {
        self.database
    }
    fn key_by_hash(
        &self,
        key_hash: &str,
        check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, KeyReadFailure<Error>>> + Send {
        self.calls
            .lock()
            .unwrap()
            .push(format!("key:{key_hash}:{check_db_only}"));
        ready(match self.failure {
            Some(401) => Err(KeyReadFailure::Refused),
            Some(503) => Err(KeyReadFailure::DatabaseUnavailable {
                message: "outage".to_owned(),
            }),
            Some(_) => Err(KeyReadFailure::Other(Error::other("original"))),
            None => Ok(self.key.clone()),
        })
    }
    fn user_by_id(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Option<LiteLLMUserTable>, Error>> + Send {
        self.calls.lock().unwrap().push(format!("user:{user_id}"));
        ready(self.owner.clone().map_err(|()| Error::other("owner read")))
    }
}
#[derive(Default)]
pub(super) struct Gates {
    pub fail_route: bool,
    pub fail_common: bool,
    pub calls: Mutex<Vec<&'static str>>,
}
#[derive(Clone, Copy)]
enum GateStep {
    Route,
    Common,
}
type GateResult = Result<(), GateFailure<Error>>;
impl Gates {
    fn check(&self, key: &UserAPIKeyAuth, step: GateStep) -> GateResult {
        if !format!("{key:?}").contains("budget_reservation: None") {
            return Err(GateFailure::Rejected(Error::other(
                "stale budget reservation",
            )));
        }
        let (name, failure) = match step {
            GateStep::Route => (
                "route",
                self.fail_route.then_some(GateFailure::Unclassified),
            ),
            GateStep::Common => (
                "common",
                self.fail_common
                    .then(|| GateFailure::Rejected(Error::other("common"))),
            ),
        };
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name);
        failure.map_or(Ok(()), Err)
    }
}
impl AdmissionGates for Gates {
    type Rejection = Error;
    fn pre_db_read_checks(
        &self,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = GateResult> + Send {
        ready(Ok(()))
    }
    fn route_allowed(&self, key: &UserAPIKeyAuth, _request: &AdmissionRequest) -> GateResult {
        self.check(key, GateStep::Route)
    }
    fn common_checks(
        &self,
        key: &UserAPIKeyAuth,
        _request: &AdmissionRequest,
    ) -> impl Future<Output = GateResult> + Send {
        ready(self.check(key, GateStep::Common))
    }
}
pub(super) fn key(fields: &str) -> UserAPIKeyAuth {
    let input: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(input)).unwrap()
}
pub(super) fn live() -> LiveAdmission<Store, Gates> {
    LiveAdmission {
        store: Store {
            database: true,
            key: key(r#"{"user_id":"owner"}"#),
            failure: None,
            owner: Ok(None),
            calls: Mutex::new(Vec::new()),
        },
        gates: Gates::default(),
        settings: LiveAdmissionSettings {
            master_key: None,
            admin_name: "default_user_id".to_owned(),
        },
    }
}
pub(super) fn request() -> AdmissionRequest {
    AdmissionRequest {
        route: "/mcp".to_owned(),
        method: Method::POST,
        headers: HeaderMap::new(),
        client_ip: None,
        body: Bytes::new(),
    }
}

pub(super) fn fault(kind: ErrorType, cause: Option<Box<DbError>>) -> DbError {
    DbError {
        error_type: kind,
        message: "fault".to_owned(),
        code: None,
        meta_code: None,
        traceback_modules: Vec::new(),
        cause,
    }
}
