#![cfg(test)]

use betterlite_auth::auth_org_lookup::ports::{OrgCache as _, OrgStore as _};
use betterlite_auth::auth_prefetch::permission::lookup::ObjectPermissionCache as _;
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore as _;
use betterlite_auth::auth_team_lookup::ports::{TeamCache as _, TeamStore as _};
use betterlite_auth::membership_load::cache::MembershipCache as _;
use betterlite_auth::membership_load::rows::TeamMembershipRows as _;
use betterlite_db::budget_permission_rows::JsonData;

use crate::auto_router_access::fixtures::scenario::input::{FailureInput, Scenario};
use crate::auto_router_access::fixtures::scenario::outcome::Outcome;
use crate::auto_router_access::fixtures::scenario::run::run_scenario;
use crate::auto_router_access::fixtures::wiring::{
    MembershipRowsFake, NoMembershipCache, NoOrgCache, NoPermissionStore, NoPermissions,
    NoTeamCache, OrgStoreFake, TeamStoreFake,
};

mod tables;

const NO_DB_CONNECTED: &str =
    "No DB Connected. See - https://docs.litellm.ai/docs/proxy/virtual_keys";

#[test]
fn scenario_defaults_to_a_database() {
    let scenario: Scenario = serde_json::from_str(r#"{"request_kwargs": {}}"#).unwrap();
    assert!(scenario.database);
}

// the behavior and boundary tables run in the package that owns the mutants, so a broken check fails here
#[tokio::test]
async fn fixture_team_fakes_answer() {
    let cache = NoTeamCache;
    assert!(cache.read_team("team-1").await.unwrap().is_none());
    assert!(cache.read_access_group("group-1").await.unwrap().is_none());
    let store = TeamStoreFake {
        row: Some(JsonData::Null),
        missing: false,
        unavailable: false,
    };
    assert_eq!(
        store.find_team("team-1", false).await.unwrap(),
        Some(JsonData::Null)
    );
    assert!(store.find_by_alias("alias").await.unwrap().is_empty());
    assert!(
        store
            .find_access_group("group-1", false)
            .await
            .unwrap()
            .is_none()
    );
    let missing = TeamStoreFake {
        row: None,
        missing: true,
        unavailable: false,
    };
    assert!(missing.find_team("team-1", false).await.unwrap().is_none());
    let unavailable = TeamStoreFake {
        row: None,
        missing: false,
        unavailable: true,
    };
    let error = unavailable.find_team("team-1", false).await.unwrap_err();
    assert_eq!(error.to_string(), "the table read failed");
}

#[tokio::test]
async fn fixture_membership_fakes_answer() {
    let cache = NoMembershipCache;
    assert!(cache.read("key", false).await.unwrap().is_none());
    assert_eq!(cache.management_ttl().to_bits(), 60.0_f64.to_bits());
    let empty = MembershipRowsFake {
        row: None,
        failed: false,
        pending: false,
    };
    assert!(
        empty
            .find_membership("user-1", "team-1")
            .await
            .unwrap()
            .is_none()
    );
    let failed = MembershipRowsFake {
        row: None,
        failed: true,
        pending: false,
    };
    let error = failed
        .find_membership("user-1", "team-1")
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), NO_DB_CONNECTED);
}

#[tokio::test]
async fn fixture_object_fakes_answer() {
    let permissions = NoPermissions;
    assert!(permissions.read("key").await.unwrap().is_none());
    assert_eq!(permissions.management_ttl().to_bits(), 60.0_f64.to_bits());
    let store = NoPermissionStore;
    assert!(store.find_permission("permission").await.unwrap().is_none());
    let cache = NoOrgCache;
    assert!(cache.read_org("key", false).await.unwrap().is_none());
    assert!(cache.read_project("key").await.unwrap().is_none());
    assert_eq!(cache.management_ttl().to_bits(), 60.0_f64.to_bits());
}

#[tokio::test]
async fn fixture_organization_fakes_answer() {
    let store = OrgStoreFake {
        organization: Some("org-1".to_owned()),
        project: Some("project-1".to_owned()),
        organization_failed: false,
        project_failed: false,
    };
    assert_eq!(
        store.find_org("org-1", false).await.unwrap().as_deref(),
        Some("org-1")
    );
    assert_eq!(
        store.find_project("project-1").await.unwrap().as_deref(),
        Some("project-1")
    );
    assert!(store.find_by_alias("alias").await.unwrap().is_empty());
    let absent = OrgStoreFake {
        organization: None,
        project: None,
        organization_failed: false,
        project_failed: false,
    };
    assert!(absent.find_org("org-1", false).await.unwrap().is_none());
    let organization_failed = OrgStoreFake {
        organization: None,
        project: None,
        organization_failed: true,
        project_failed: false,
    };
    let org_error = organization_failed
        .find_org("org-1", false)
        .await
        .unwrap_err();
    assert_eq!(org_error.to_string(), NO_DB_CONNECTED);
    let project_failed = OrgStoreFake {
        organization: None,
        project: None,
        organization_failed: false,
        project_failed: true,
    };
    let project_error = project_failed.find_project("project-1").await.unwrap_err();
    assert_eq!(project_error.to_string(), NO_DB_CONNECTED);
}
