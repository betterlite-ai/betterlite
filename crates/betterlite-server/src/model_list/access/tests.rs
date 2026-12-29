#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_auth::auth_model_lists::providers::ProviderModels as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_server_management::model_listing::access::{
    AccessLookups, NotAMember, TeamListing, TeamMissing,
};

use super::Snapshot;
use crate::model_list::discovery::{Execution, Listing};
use crate::routes::tests::{empty_config, state_for};

#[derive(Default)]
struct Reads {
    count: AtomicUsize,
}

#[async_trait]
impl AccessLookups for Reads {
    async fn team(&self, team_id: &str) -> Result<Option<TeamListing>, TeamMissing> {
        self.count.fetch_add(1, Ordering::Relaxed);
        if team_id == "missing" {
            return Err(TeamMissing {
                team_id: team_id.to_owned(),
            });
        }
        Ok(Some(TeamListing {
            team_id: team_id.to_owned(),
            models: vec!["ollama/*".to_owned()],
            access_group_ids: vec!["public".to_owned()],
        }))
    }

    async fn validate_membership(
        &self,
        _key: &UserAPIKeyAuth,
        _team: &TeamListing,
    ) -> Result<(), NotAMember> {
        self.count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn team_access_group_models(&self, _team: Option<&TeamListing>) -> Vec<String> {
        self.count.fetch_add(1, Ordering::Relaxed);
        vec!["team".to_owned()]
    }

    async fn key_access_group_models(
        &self,
        _key: &UserAPIKeyAuth,
        _team: Option<&TeamListing>,
    ) -> Vec<String> {
        self.count.fetch_add(1, Ordering::Relaxed);
        vec!["key".to_owned()]
    }

    async fn agent_ceiling(&self, _agent_id: &str) -> Option<BTreeSet<String>> {
        self.count.fetch_add(1, Ordering::Relaxed);
        Some(BTreeSet::from(["agent".to_owned()]))
    }
}

async fn read_grants(access: &Snapshot<'_, Reads>) {
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let team = access.team("red").await.unwrap().unwrap();
    assert_eq!(team.models, ["ollama/*"]);
    access.validate_membership(&key, &team).await.unwrap();
    assert_eq!(access.team_access_group_models(Some(&team)).await, ["team"]);
    assert_eq!(
        access.key_access_group_models(&key, Some(&team)).await,
        ["key"]
    );
    assert_eq!(
        access.agent_ceiling("caller").await.unwrap(),
        BTreeSet::from(["agent".to_owned()])
    );
}

#[tokio::test]
async fn reads_grants_once() {
    let state = state_for(&empty_config());
    let providers = Listing::from(&state.auth_model_lists.providers);
    let snapshot = Snapshot::from((Reads::default(), &providers));
    read_grants(&snapshot).await;
    read_grants(&snapshot).await;
    assert_eq!(snapshot.source.count.load(Ordering::Relaxed), 5);
}

#[tokio::test]
async fn waits_for_provider_answers() {
    let mut config = empty_config();
    config.sections.available_models.check_provider_endpoint = true;
    let state = state_for(&config);
    let providers = Listing::from(&state.auth_model_lists.providers);
    let snapshot = Snapshot::from((Reads::default(), &providers));
    assert!(!providers.resolve(Execution::Worker).await.unwrap());
    assert_eq!(
        providers.valid_models(Some("openai"), None),
        Some(Vec::new())
    );
    assert_eq!(
        snapshot.agent_ceiling("caller").await,
        Some(BTreeSet::new())
    );
    assert_eq!(snapshot.source.count.load(Ordering::Relaxed), 0);
    assert!(providers.resolve(Execution::Worker).await.unwrap());
    assert_eq!(
        providers.valid_models(Some("openai"), None),
        Some(Vec::new())
    );
    assert_eq!(
        snapshot.agent_ceiling("caller").await.unwrap(),
        BTreeSet::from(["agent".to_owned()])
    );
    assert_eq!(snapshot.source.count.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn retains_missing_team() {
    let state = state_for(&empty_config());
    let providers = Listing::from(&state.auth_model_lists.providers);
    let snapshot = Snapshot::from((Reads::default(), &providers));
    let original = snapshot.team("missing").await.unwrap_err();
    let replayed = snapshot.team("missing").await.unwrap_err();
    assert_eq!(original.team_id, "missing");
    assert_eq!(replayed.team_id, original.team_id);
    assert_eq!(snapshot.source.count.load(Ordering::Relaxed), 1);
}
