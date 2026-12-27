#![cfg(test)]

use std::collections::BTreeSet;
use std::future::ready;
use std::sync::Mutex;

use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_base::management_rbac::{FeatureAccessError, FeatureName};
use deadpool_postgres::PoolError;
use rstest::rstest;

use super::AgentActivityResolver;
use crate::agent_daily_activity::error::AgentActivityError;
use crate::agent_daily_activity::ports::{
    AgentGrants, AgentRow, AgentRows, AgentsFeatureGate, FeatureError, StoreError,
};
use crate::agent_daily_activity::postgres::AgentDatabase;

#[derive(Default)]
pub(crate) struct Gate {
    pub(crate) deny_on: Option<usize>,
    pub(crate) calls: Mutex<usize>,
}

impl AgentsFeatureGate for Gate {
    fn check_agents(
        &self,
        _: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<(), FeatureError>> + Send {
        let mut calls = self.calls.lock().unwrap();
        *calls = calls.saturating_add(1);
        if Some(*calls) == self.deny_on {
            return ready(Err(FeatureAccessError::Disabled(FeatureName::Agents)));
        }
        ready(Ok(()))
    }
}

pub(crate) struct Grants {
    pub(crate) access: Option<AgentAccess>,
    pub(crate) asked: Mutex<bool>,
}

impl AgentGrants for Grants {
    fn agent_access(
        &self,
        _: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        *self.asked.lock().unwrap() = true;
        ready(
            self.access
                .clone()
                .ok_or(AgentAccessError::PolicyUnavailable),
        )
    }
}

#[derive(Default)]
pub(crate) struct Rows {
    all: Mutex<bool>,
    owner: Mutex<Option<String>>,
    ids: Mutex<Option<Vec<String>>>,
    pub(crate) fail: bool,
    pub(crate) outage: bool,
}

impl Rows {
    fn read(&self, ids: &[String]) -> Result<Vec<AgentRow>, StoreError> {
        if self.outage {
            return Err(DbError::Pool {
                source: PoolFailure {
                    driver: PoolError::Closed,
                },
            });
        }
        if self.fail {
            return Err(DbError::CreateNull);
        }
        Ok(ids
            .iter()
            .filter(|id| id.as_str() != "unknown")
            .map(|id| AgentRow {
                agent_id: id.clone(),
                agent_name: format!("agent {id}"),
            })
            .collect())
    }

    fn assert_idle(&self) {
        assert!(!*self.all.lock().unwrap());
        assert_eq!(*self.owner.lock().unwrap(), None);
        assert_eq!(*self.ids.lock().unwrap(), None);
    }
}

impl AgentRows for Rows {
    fn all_agents(&self) -> impl Future<Output = Result<Vec<AgentRow>, StoreError>> + Send {
        *self.all.lock().unwrap() = true;
        ready(self.read(&strings(&["other", "first"])))
    }
    fn agents_created_by(
        &self,
        user_id: &str,
    ) -> impl Future<Output = Result<Vec<AgentRow>, StoreError>> + Send {
        *self.owner.lock().unwrap() = Some(user_id.to_owned());
        ready(self.read(&strings(&["z", "a", "a"])))
    }
    fn agents_with_ids(
        &self,
        agent_ids: &[String],
    ) -> impl Future<Output = Result<Vec<AgentRow>, StoreError>> + Send {
        *self.ids.lock().unwrap() = Some(agent_ids.to_vec());
        ready(self.read(agent_ids))
    }
}

pub(crate) fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|id| String::from(*id)).collect()
}

pub(crate) type Resolver = AgentActivityResolver<Grants, Rows, Gate>;

pub(crate) fn resolver(access: Option<AgentAccess>) -> Resolver {
    AgentActivityResolver {
        grants: Grants {
            access,
            asked: Mutex::new(false),
        },
        rows: Rows::default(),
        features: Gate::default(),
    }
}

fn auth(fields: &str) -> UserAPIKeyAuth {
    caller_through_key_stage(fields)
        .principal
        .source_key
        .0
        .unwrap()
}

const USER: &str = r#"{"user_id":"alice","user_role":"internal_user"}"#;
const ADMIN: &str = r#"{"user_role":"proxy_admin"}"#;
const VIEWER: &str = r#"{"user_role":"proxy_admin_viewer"}"#;

#[rstest]
#[case::user(USER)]
#[case::admin(ADMIN)]
#[tokio::test]
async fn gate_before_all_reads(#[case] fields: &str) {
    let mut scope = resolver(None);
    scope.features.deny_on = Some(1);
    let error = scope.resolve_scope(None, &auth(fields)).await.unwrap_err();
    assert!(matches!(
        error,
        AgentActivityError::Feature(FeatureAccessError::Disabled(FeatureName::Agents))
    ));
    assert!(!*scope.grants.asked.lock().unwrap());
    scope.rows.assert_idle();
}

#[rstest]
#[case::admin(ADMIN)]
#[case::viewer(VIEWER)]
#[tokio::test]
async fn admin_keeps_repeated_ids(#[case] fields: &str) {
    let scope = resolver(None);
    let ids = Some(strings(&["z", "unknown", "z", "a"]));
    let answer = scope
        .resolve_scope(ids.clone(), &auth(fields))
        .await
        .unwrap();
    assert_eq!(answer.agent_ids, ids);
    assert_eq!(*scope.rows.ids.lock().unwrap(), ids);
    assert!(!*scope.grants.asked.lock().unwrap());
    assert_eq!(answer.agent_metadata.len(), 2);
    assert_eq!(
        serde_json::to_string(&answer.agent_metadata).unwrap(),
        r#"{"a":{"agent_name":"agent a"},"z":{"agent_name":"agent z"}}"#
    );
}

#[tokio::test]
async fn admin_none_reads_every_row() {
    let scope = resolver(None);
    let answer = scope.resolve_scope(None, &auth(ADMIN)).await.unwrap();
    assert_eq!(answer.agent_ids, None);
    assert!(*scope.rows.all.lock().unwrap());
    assert_eq!(answer.agent_metadata["other"].agent_name, "agent other");
    assert_eq!(answer.agent_metadata.len(), 2);
    assert_eq!(*scope.features.calls.lock().unwrap(), 1);
    assert!(!*scope.grants.asked.lock().unwrap());
}

#[tokio::test]
async fn admin_empty_stays_empty() {
    let scope = resolver(None);
    let answer = scope
        .resolve_scope(Some(Vec::new()), &auth(VIEWER))
        .await
        .unwrap();
    assert_eq!(answer.agent_ids, Some(Vec::new()));
    assert!(answer.agent_metadata.is_empty());
    scope.rows.assert_idle();
}

#[rstest]
#[case::all(None, strings(&["a","z"]))]
#[case::empty(Some(Vec::new()),strings(&["a","z"]))]
#[case::filter(Some(strings(&["z","b","a","z"])),strings(&["z","a","z"]))]
#[tokio::test]
async fn only_created_agents(
    #[case] requested: Option<Vec<String>>,
    #[case] expected: Vec<String>,
) {
    let scope = resolver(Some(AgentAccess::Unrestricted));
    let answer = scope.resolve_scope(requested, &auth(USER)).await.unwrap();
    assert_eq!(answer.agent_ids.as_ref(), Some(&expected));
    assert_eq!(scope.rows.owner.lock().unwrap().as_deref(), Some("alice"));
    assert_eq!(*scope.rows.ids.lock().unwrap(), Some(expected));
    assert_eq!(answer.agent_metadata.len(), 2);
}

#[rstest]
#[case::omitted(None,strings(&["legacy","other","unknown"]))]
#[case::empty(Some(Vec::new()),strings(&["legacy","other","unknown"]))]
#[case::subset(Some(strings(&["other","a","legacy","other"])),strings(&["other","legacy","other"]))]
#[tokio::test]
async fn raw_grants_without_ownership(
    #[case] requested: Option<Vec<String>>,
    #[case] expected: Vec<String>,
) {
    let granted = BTreeSet::from_iter(strings(&["unknown", "other", "legacy"]));
    let scope = resolver(Some(AgentAccess::Restricted(granted)));
    let answer = scope.resolve_scope(requested, &auth(USER)).await.unwrap();
    assert_eq!(answer.agent_ids.as_ref(), Some(&expected));
    assert_eq!(*scope.rows.ids.lock().unwrap(), Some(expected));
    assert_eq!(*scope.rows.owner.lock().unwrap(), None);
    assert_eq!(answer.agent_metadata.len(), 2);
    assert_eq!(answer.agent_metadata["legacy"].agent_name, "agent legacy");
}

#[rstest]
#[case::anonymous("{}", AgentAccess::Unrestricted, None)]
#[case::denied(USER, AgentAccess::Restricted(BTreeSet::new()), None)]
#[case::no_match(USER,AgentAccess::Restricted(BTreeSet::from([String::from("a")])),Some(strings(&["",""])))]
#[tokio::test]
async fn no_permitted_rows(
    #[case] fields: &str,
    #[case] access: AgentAccess,
    #[case] requested: Option<Vec<String>>,
) {
    let scope = resolver(Some(access));
    let answer = scope.resolve_scope(requested, &auth(fields)).await.unwrap();
    assert_eq!(answer.agent_ids, Some(Vec::new()));
    assert!(answer.agent_metadata.is_empty());
    scope.rows.assert_idle();
}

#[tokio::test]
async fn grant_error_prevents_reads() {
    let scope = resolver(None);
    let error = scope.resolve_scope(None, &auth(USER)).await.unwrap_err();
    assert!(matches!(
        error,
        AgentActivityError::Access(AgentAccessError::PolicyUnavailable)
    ));
    scope.rows.assert_idle();
}

#[rstest]
#[case::owner(USER, None)]
#[case::all(ADMIN, None)]
#[case::ids(VIEWER,Some(strings(&["a"])))]
#[tokio::test]
async fn row_error_is_preserved(#[case] fields: &str, #[case] requested: Option<Vec<String>>) {
    let mut scope = resolver(Some(AgentAccess::Unrestricted));
    scope.rows.fail = true;
    let error = scope
        .resolve_scope(requested, &auth(fields))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        AgentActivityError::Store(DbError::CreateNull)
    ));
}

#[tokio::test]
async fn empty_ids_need_no_pool() {
    let database = AgentDatabase { stores: None };
    assert!(database.agents_with_ids(&[]).await.unwrap().is_empty());
    assert!(matches!(
        database.all_agents().await,
        Err(DbError::NoDbConnected)
    ));
    assert!(matches!(
        database.agents_with_ids(&strings(&["a"])).await,
        Err(DbError::NoDbConnected)
    ));
}
