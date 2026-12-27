#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::ready;
use std::sync::{Arc, Mutex};

use betterlite_auth::agent_access::error::AgentAccessError;
use betterlite_auth::agent_access::reads::{GrantSources, HumanSources, TargetAgents};
use betterlite_auth::agent_access::resolver::AgentAccessResolver;
use betterlite_auth::agent_access_groups::access::AgentAccess;
use betterlite_auth::agent_policy::admission::managed_agent_policy;
use betterlite_auth::agent_policy::{AgentResponse, ManagedAgentContext, ManagedAgentMode};
use betterlite_auth::agent_registry::{AgentRegistry, AgentRegistryApi as _};
use betterlite_auth::auth_admission::managed::admit_actor;
use betterlite_auth::auth_admission::ports::ManagedAdmission;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::identity::{AgentIdentityFailure, FailureCode};
use betterlite_auth::managed_admission::admit::admit_managed_actor;
use betterlite_auth::managed_admission::error::AdmissionError;
use betterlite_auth::managed_admission::invoke::prepare_agent_invocation;
use betterlite_auth::managed_admission::ports::{AdmissionStore, InvocationSources, ReadThrough};
use betterlite_auth::managed_admission::{managed_marks, managed_token};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_server_base::registry_read_through::{RegistryReadThrough, Resync, ResyncError};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;

use super::{AgentAdmission, SharedLookup};

mod postgres;

const MANAGED: &str = r#"{"agent_id":"agent-1","agent_name":"managed-agent","agent_card_params":{},"identity_managed":true,"litellm_params":{"cost_per_query":0.25},"identity":{"agent_id":"agent-1","provider":"microsoft_entra","tenant_id":"tenant","client_id":"client","issuer":"issuer","revision":"rev-1"}}"#;
const PLAIN: &str = r#"{"agent_id":"plain","agent_name":"plain-agent","agent_card_params":{}}"#;

type Port<Store> = AgentAdmission<Store, RecordedReads, KeyGrants, StoredTargets, OwnContext>;

// the identity store over rows held in memory; a set failure answers every agent read
struct MemoryStore {
    rows: BTreeMap<String, AgentResponse>,
    retired: BTreeSet<String>,
    failure: Option<AgentIdentityFailure>,
}

impl AdmissionStore for MemoryStore {
    fn agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<AgentResponse>, AgentIdentityFailure>> + Send {
        let found = self.rows.get(agent_id).cloned();
        ready(self.failure.clone().map_or(Ok(found), Err))
    }

    fn retired_agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<bool, AgentIdentityFailure>> + Send {
        ready(Ok(self.retired.contains(agent_id)))
    }
}

// a read-through that never finds the agent and keeps every name it was asked for
#[derive(Default)]
struct RecordedReads {
    asked: Mutex<Vec<String>>,
}

impl ReadThrough for RecordedReads {
    fn attempt(&self, agent_id_or_name: &str) -> impl Future<Output = bool> + Send {
        self.asked.lock().unwrap().push(agent_id_or_name.to_owned());
        ready(false)
    }
}

// the key and team grants: the listed agent ids, or a refusal with this status
struct KeyGrants {
    granted: Result<BTreeSet<String>, u16>,
}

impl GrantSources for KeyGrants {
    fn key_team_access(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(
            self.granted
                .clone()
                .map(AgentAccess::Restricted)
                .map_err(refusal),
        )
    }

    fn caller_access(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(Ok(AgentAccess::Unrestricted))
    }

    // only a managed actor's grouped grants read the strict key grants, and no case reaches them
    fn key_access_strict(
        &self,
        _auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<AgentAccess, AgentAccessError>> + Send {
        ready(Ok(AgentAccess::Restricted(BTreeSet::new())))
    }

    fn access_group_ceiling(
        &self,
        _auth: Option<&UserAPIKeyAuth>,
        _strict: bool,
    ) -> impl Future<Output = Result<Option<BTreeSet<String>>, AgentAccessError>> + Send {
        ready(Ok(None))
    }

    fn managed_ceilings(
        &self,
        _agent_id: &str,
        _access_group_ids: &[String],
    ) -> impl Future<Output = Result<Vec<BTreeSet<String>>, AgentAccessError>> + Send {
        ready(Ok(Vec::new()))
    }
}

// the resolver's view of the rows the store holds; None is a server without a database
struct StoredTargets {
    rows: Option<BTreeMap<String, AgentResponse>>,
}

impl TargetAgents for StoredTargets {
    fn has_database(&self) -> bool {
        self.rows.is_some()
    }

    fn agent(
        &self,
        agent_id: &str,
    ) -> impl Future<Output = Result<Option<AgentResponse>, AgentIdentityFailure>> + Send {
        ready(Ok(self
            .rows
            .as_ref()
            .and_then(|rows| rows.get(agent_id).cloned())))
    }
}

// the caller is its own only grant context, and no key or user is reloaded
struct OwnContext;

impl HumanSources for OwnContext {
    fn reload_admitted_key(
        &self,
        _key_hash: &SecretString,
        _check_db_only: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }

    fn reload_admitted_user(
        &self,
        _user_id: &str,
        _requires_fresh_policy: bool,
    ) -> impl Future<Output = Result<UserAPIKeyAuth, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }

    fn admitted_subject_sources(
        &self,
        _human: &UserAPIKeyAuth,
        _allowed_team_ids: Option<&BTreeSet<String>>,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, AgentAccessError>> + Send {
        ready(Err(AgentAccessError::PolicyUnavailable))
    }

    fn effective_contexts(
        &self,
        auth: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Vec<UserAPIKeyAuth>, AgentAccessError>> + Send {
        ready(Ok(vec![auth.clone()]))
    }
}

// what one call decided: the refusal it answered with and the marks it left on the auth
#[derive(Debug, PartialEq, Eq)]
struct Decision {
    refusal: Option<(u16, String)>,
    managed: Option<String>,
    billing: Option<String>,
    fresh: bool,
    price: Option<Decimal>,
}

fn decision(outcome: Result<(), AdmissionError>, auth: &UserAPIKeyAuth) -> Decision {
    let marks = managed_marks(auth);
    Decision {
        refusal: outcome.err().map(|error| (error.status, error.detail)),
        managed: managed_agent_policy(Some(auth)).map(|policy| policy.agent_id.clone()),
        billing: marks.billing_agent_policy.map(|policy| policy.agent_id),
        fresh: marks.requires_fresh_policy,
        price: marks.agent_invocation_cost,
    }
}

const fn passed() -> Decision {
    Decision {
        refusal: None,
        managed: None,
        billing: None,
        fresh: false,
        price: None,
    }
}

fn refused(status: u16, detail: &str) -> Decision {
    Decision {
        refusal: Some((status, detail.to_owned())),
        managed: None,
        billing: None,
        fresh: false,
        price: None,
    }
}

fn admitted(agent_id: &str) -> Decision {
    let policy = Some(agent_id.to_owned());
    Decision {
        refusal: None,
        managed: policy.clone(),
        billing: policy,
        fresh: true,
        price: None,
    }
}

fn invoked(agent_id: &str, price: Decimal) -> Decision {
    Decision {
        refusal: None,
        managed: None,
        billing: Some(agent_id.to_owned()),
        fresh: false,
        price: Some(price),
    }
}

fn refusal(status: u16) -> AgentAccessError {
    AgentAccessError::Rejected {
        status,
        detail: String::from("grant lookup refused"),
    }
}

fn agent(fields: &str) -> AgentResponse {
    serde_json::from_str(fields).unwrap()
}

fn store(agents: &[&str], retired: &[&str], failure: Option<AgentIdentityFailure>) -> MemoryStore {
    MemoryStore {
        rows: agents
            .iter()
            .map(|fields| {
                let row = agent(fields);
                (row.agent_id.clone(), row)
            })
            .collect(),
        retired: retired
            .iter()
            .map(|agent_id| (*agent_id).to_owned())
            .collect(),
        failure,
    }
}

fn unavailable(message: &str) -> AgentIdentityFailure {
    AgentIdentityFailure {
        code: FailureCode::PolicyUnavailable,
        message: message.to_owned(),
    }
}

// both agents are registered, as the startup load leaves them, whatever the store holds
fn port<Store>(
    store: Option<Store>,
    targets: StoredTargets,
    granted: Result<BTreeSet<String>, u16>,
) -> Port<Store> {
    let registry = Arc::new(AgentRegistry::default());
    registry.register_agent(agent(MANAGED));
    registry.register_agent(agent(PLAIN));
    let access = Arc::new(AgentAccessResolver {
        registry: Arc::clone(&registry),
        grants: KeyGrants { granted },
        targets,
        humans: OwnContext,
    });
    AgentAdmission {
        registry,
        access,
        read_through: RecordedReads::default(),
        store,
    }
}

fn in_memory(memory: MemoryStore, granted: Result<BTreeSet<String>, u16>) -> Port<MemoryStore> {
    let targets = StoredTargets {
        rows: Some(memory.rows.clone()),
    };
    port(Some(memory), targets, granted)
}

fn without_database() -> Port<MemoryStore> {
    port(None, StoredTargets { rows: None }, Ok(BTreeSet::new()))
}

fn granted(agent_ids: &[&str]) -> BTreeSet<String> {
    agent_ids
        .iter()
        .map(|agent_id| (*agent_id).to_owned())
        .collect()
}

// an agent key bound to agent_id, with the context its identity token verified
fn actor(agent_id: &str, context: Option<ManagedAgentContext>) -> UserAPIKeyAuth {
    let fields = BTreeMap::from([(
        String::from("agent_id"),
        JsonData::String(agent_id.to_owned()),
    )]);
    managed_token(fields, context).unwrap()
}

// a plain key with no token, so a managed target reads its grants without a key reload
fn caller() -> UserAPIKeyAuth {
    let fields = BTreeMap::from([(
        String::from("user_id"),
        JsonData::String(String::from("caller")),
    )]);
    managed_token(fields, None).unwrap()
}

fn autonomous(agent_id: &str) -> ManagedAgentContext {
    ManagedAgentContext {
        agent_id: agent_id.to_owned(),
        binding_revision: Some(String::from("rev-1")),
        mode: ManagedAgentMode::Autonomous,
        user_id: None,
        subject_oid: None,
    }
}

#[tokio::test]
async fn plain_key_needs_the_port_even_without_a_database() {
    let mut auth = actor("plain", None);
    let missing = admit_actor(&mut auth, None).await.unwrap_err();
    assert_eq!(
        *missing,
        AuthFailure::Http {
            detail: String::from("Managed agent policy requires a database"),
            param: None,
            status_code: 503,
            invalid_virtual_key: false,
        }
    );
    let admission: Arc<dyn ManagedAdmission> = Arc::new(without_database());
    admit_actor(&mut auth, Some(admission.as_ref()))
        .await
        .unwrap();
    assert!(managed_agent_policy(Some(&auth)).is_none());
}

#[rstest]
#[case::managed_agent("agent-1", refused(503, "Managed agent policy requires a database"))]
#[case::plain_agent("plain", passed())]
#[tokio::test]
async fn without_a_database_admit_refuses_only_a_managed_agent(
    #[case] agent_id: &str,
    #[case] expected: Decision,
) {
    let admission = without_database();
    let mut auth = actor(agent_id, None);
    let outcome = admission.admit(&mut auth).await;
    assert_eq!(decision(outcome, &auth), expected);
}

#[rstest]
#[case::managed_target(
    "managed-agent",
    refused(503, "Managed agent policy requires a database")
)]
#[case::plain_target("plain-agent", passed())]
#[tokio::test]
async fn without_a_database_prepare_refuses_only_a_managed_target(
    #[case] target: &str,
    #[case] expected: Decision,
) {
    let admission = without_database();
    let mut auth = caller();
    let outcome = admission.prepare(&mut auth, target, true).await;
    assert_eq!(decision(outcome, &auth), expected);
}

#[rstest]
#[case::managed_actor(store(&[MANAGED], &[], None), "agent-1", Some(autonomous("agent-1")), admitted("agent-1"))]
#[case::plain_actor(store(&[PLAIN], &[], None), "plain", None, passed())]
#[case::retired_actor(store(&[], &["agent-1"], None), "agent-1", None, refused(403, "Agent no longer exists"))]
#[case::unreadable_store(
    store(&[MANAGED], &[], Some(unavailable("Agent policy could not be loaded"))),
    "agent-1",
    None,
    refused(503, "Agent policy could not be loaded")
)]
#[tokio::test]
async fn admit_forwards_the_store_registry_and_resolver(
    #[case] memory: MemoryStore,
    #[case] agent_id: &str,
    #[case] context: Option<ManagedAgentContext>,
    #[case] expected: Decision,
) {
    let admission = in_memory(memory, Ok(granted(&[])));
    let mut through_port = actor(agent_id, context);
    let mut direct = through_port.clone();
    let ported = admission.admit(&mut through_port).await;
    let called = Box::pin(admit_managed_actor(
        &mut direct,
        admission.store.as_ref(),
        &admission.registry,
        &admission.access,
    ))
    .await;
    assert_eq!(decision(ported, &through_port), expected);
    assert_eq!(decision(called, &direct), expected);
}

#[rstest]
#[case::billable_call(Ok(granted(&["agent-1"])), true, invoked("agent-1", Decimal::new(25, 2)))]
#[case::free_call(Ok(granted(&["agent-1"])), false, invoked("agent-1", Decimal::ZERO))]
#[case::ungranted_caller(Ok(granted(&[])), true, refused(403, "The caller is not permitted to invoke this agent"))]
#[case::refused_grant_lookup(Err(409), true, refused(409, "grant lookup refused"))]
#[tokio::test]
async fn prepare_forwards_the_target_billable_flag_and_sources(
    #[case] grants: Result<BTreeSet<String>, u16>,
    #[case] billable: bool,
    #[case] expected: Decision,
) {
    let admission = in_memory(store(&[MANAGED], &[], None), grants);
    let mut through_port = caller();
    let mut direct = through_port.clone();
    let ported = admission
        .prepare(&mut through_port, "managed-agent", billable)
        .await;
    let sources = InvocationSources {
        store: admission.store.as_ref(),
        read_through: &admission.read_through,
    };
    let called = Box::pin(prepare_agent_invocation(
        &mut direct,
        "managed-agent",
        billable,
        &sources,
        &admission.access,
    ))
    .await;
    assert_eq!(decision(ported, &through_port), expected);
    assert_eq!(decision(called, &direct), expected);
}

#[tokio::test]
async fn prepare_refuses_a_managed_target_the_store_no_longer_holds() {
    let admission = in_memory(store(&[], &[], None), Ok(granted(&["agent-1"])));
    let mut auth = caller();
    let outcome = admission.prepare(&mut auth, "managed-agent", true).await;
    assert_eq!(
        decision(outcome, &auth),
        refused(403, "Invoked agent no longer exists")
    );
}

#[tokio::test]
async fn prepare_asks_the_read_through_once_for_an_unregistered_target() {
    let admission = in_memory(store(&[MANAGED], &[], None), Ok(granted(&["agent-1"])));
    let mut auth = caller();
    let outcome = admission.prepare(&mut auth, "unregistered", true).await;
    assert_eq!(decision(outcome, &auth), passed());
    assert_eq!(
        *admission.read_through.asked.lock().unwrap(),
        [String::from("unregistered")]
    );
}

struct Reload {
    registry: Arc<AgentRegistry>,
    asked: Arc<Mutex<Vec<String>>>,
}

impl Resync for Reload {
    fn resync(&self, key: &str) -> impl Future<Output = Result<bool, ResyncError>> + Send {
        self.asked.lock().unwrap().push(key.to_owned());
        let found = key == "managed-agent";
        if found {
            self.registry.register_agent(agent(MANAGED));
        }
        ready(Ok(found))
    }
}

#[tokio::test(start_paused = true)]
async fn prepare_shares_misses_and_checks_a_reloaded_target() {
    let AgentAdmission {
        registry,
        access,
        store,
        ..
    } = without_database();
    registry.deregister_agent("managed-agent");
    let asked = Arc::new(Mutex::new(Vec::new()));
    let lookup = Arc::new(RegistryReadThrough::new(Reload {
        registry: Arc::clone(&registry),
        asked: Arc::clone(&asked),
    }));
    let admission = AgentAdmission {
        registry,
        access,
        store,
        read_through: SharedLookup(Arc::clone(&lookup)),
    };
    assert!(!lookup.attempt("absent").await);
    assert!(!admission.read_through.attempt("absent").await);
    let mut auth = caller();
    let outcome = admission.prepare(&mut auth, "managed-agent", true).await;
    assert_eq!(
        decision(outcome, &auth),
        refused(503, "Managed agent policy requires a database")
    );
    assert_eq!(*asked.lock().unwrap(), ["absent", "managed-agent"]);
}
