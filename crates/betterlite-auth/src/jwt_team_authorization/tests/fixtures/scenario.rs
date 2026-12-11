#![cfg(test)]

use super::auth::auth_model_patterns::decision::ModelAccessContext;
use super::auth::auth_model_patterns::pattern::UnresolvedProviderInference;
use super::auth::auth_team_lookup::lookup::TeamLookup;
use super::auth::jwt_claims::settings::JwtAuthSettings;
use super::auth::jwt_db_teams::ResolvedTeam;
use super::auth::jwt_provisioning::objects::{ObjectReads, ObjectRequest};
use super::auth::jwt_provisioning::sync::SyncContext;
use super::auth::jwt_team_authorization::error::AuthorizationError;
use super::auth::jwt_team_authorization::selection::RequestFacts;
use super::auth::jwt_team_authorization::{
    Authorization, AuthorizationInput, Dependencies, authorize,
};
use super::auth::jwt_team_selection::candidates::CandidateContext;
use super::auth::membership_load::MembershipLookup;
use super::auth::pass_through_registry::{
    PassThroughMetadata, PassThroughRegistry, PassThroughRouteType,
};
use betterlite_config::sections::jwt_settings::Settings;
use betterlite_config::sections::jwt_team_authorization::Settings as Policy;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

#[path = "ports.rs"]
mod ports;
#[path = "world.rs"]
pub(crate) mod world;
use self::world::World;

pub(crate) struct Scenario {
    pub(crate) world: World,
    pub(crate) settings: Settings,
    pub(crate) claim_settings: JwtAuthSettings,
    pub(crate) input: AuthorizationInput,
    pub(crate) request: RequestFacts,
    pub(crate) registry: PassThroughRegistry,
    pub(crate) enforce_rbac: bool,
}
impl Default for Scenario {
    fn default() -> Self {
        let claim_settings = serde_json::from_str(r#"{"team_id_jwt_field":"team","team_ids_jwt_field":"teams","team_alias_jwt_field":"alias","org_alias_jwt_field":"org_alias"}"#).unwrap();
        // Missing claims should reach fallback; the claim reader still knows the optional claim paths.
        Self {
            world: World::default(),
            settings: Settings::default(),
            claim_settings,
            input: input(),
            request: RequestFacts {
                route: String::from("/v1/chat/completions"),
                method: Some(String::from("POST")),
                headers: BTreeMap::new(),
                requested_model: None,
            },
            registry: PassThroughRegistry {
                root_path: String::new(),
                registrations: Vec::new(),
            },
            enforce_rbac: false,
        }
    }
}

impl Scenario {
    pub(crate) fn claims(&mut self, text: &str) {
        self.input.claims = serde_json::from_str(text).unwrap();
    }
    pub(crate) fn header(&mut self, value: &str) {
        self.request
            .headers
            .insert(String::from("x-litellm-team-id"), value.to_owned());
    }
    pub(crate) fn managed(&mut self) {
        self.input.managed = Some(
            serde_json::from_str(r#"{"agent_id":"agent","user_id":"human","mode":"delegated"}"#)
                .unwrap(),
        );
    }
    pub(crate) fn protected_route(&mut self) {
        self.registry.registrations.push((
            format!("p:exact:{}:POST", self.request.route),
            PassThroughMetadata {
                endpoint_id: String::from("protected"),
                route_type: PassThroughRouteType::Exact,
                path: self.request.route.clone(),
                methods: vec![String::from("POST")],
                auth: Some(true),
            },
        ));
    }
    pub(crate) fn events(&self) -> Vec<String> {
        self.world.events.lock().unwrap().clone()
    }
    pub(crate) fn run(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Authorization, AuthorizationError>> + Send + '_>> {
        Box::pin(async move {
            let world = Arc::new(self.world.clone());
            let (lookup, memberships) = world::lookups(&world);
            let aliases = BTreeMap::new();
            let models = ModelAccessContext {
                view: None,
                global_model_aliases: &aliases,
                compaction: None,
                provider: &UnresolvedProviderInference,
                max_recurse_depth: 100,
            };
            let result = execute(self, &world, &lookup, &memberships, &models).await;
            memberships.tasks.close();
            memberships.tasks.wait().await;
            result
        })
    }
}

async fn execute(
    scene: &Scenario,
    world: &World,
    lookup: &TeamLookup,
    memberships: &MembershipLookup,
    models: &ModelAccessContext<'_>,
) -> Result<Authorization, AuthorizationError> {
    let deps = Dependencies {
        settings: &scene.settings,
        policy: Policy {
            enforce_rbac: scene.enforce_rbac,
        },
        claim_settings: &scene.claim_settings,
        trusted_issuers: &[],
        candidates: CandidateContext {
            lookup,
            registry: &scene.registry,
            models,
        },
        memberships,
        reads: ObjectReads {
            orgs: world,
            identity: world,
            end_users: world,
        },
        sync: SyncContext {
            settings: &scene.settings,
            database_connected: true,
            writes: world,
            cache: world,
        },
        managed: world,
    };
    authorize(&scene.input, &scene.request, &deps).await
}

fn input() -> AuthorizationInput {
    AuthorizationInput {
        claims: serde_json::from_str("{}").unwrap(),
        identity: ObjectRequest {
            user_id: Some(String::from("subject")),
            user_email: Some(String::from("claim@example.org")),
            org_id: None,
            org_alias: None,
            end_user_id: Some(String::from("end")),
            team_id: None,
            valid_user_email: None,
            user_id_upsert: None,
        },
        team: ResolvedTeam::default(),
        provisioning: None,
        token: SecretString::from(String::from("verified-token")),
        agent_id: Some(String::from("unmanaged-agent")),
        managed: None,
    }
}
