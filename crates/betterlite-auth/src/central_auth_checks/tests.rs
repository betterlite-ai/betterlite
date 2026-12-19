#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::central_auth_checks::PassThroughEndpoint;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;
use tokio::time::timeout;

use crate::auth_policy_support::fetch::FetchFailure as _;
use crate::auth_team_lookup::error::TeamLookupError;
use crate::budget_primitives::carried::carry_team_and_user;
use crate::resolved_key::auth::UserAPIKeyAuth;

use super::fetch::{SlotFailure, TeamSlotFailure};
use super::input::CheckSwitch;
use super::order::run_centralized_common_checks;

mod counter_batch;
mod support;

use self::support::{
    Fixture, PLAIN, TeamAnswer, World, cached_team, deps, end_user, key, missing_team, org_lookup,
    org_lookup_with_store, organization, project, proxy, team, unavailable_team, user,
};

fn event_index<F>(events: &[String], test: F) -> usize
where
    F: Fn(&str) -> bool,
{
    events
        .iter()
        .position(|event| test(event))
        .expect("the expected event is in the log")
}

#[tokio::test]
async fn public_exemption() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    fixture.route = "/health/liveness".to_owned();
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a public route skips the checks");
    assert!(world.take().is_empty(), "an exemption performs no work");
}

#[tokio::test]
async fn pass_through_auth_not_true() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let endpoints = vec![
        PassThroughEndpoint {
            path: Some("/custom/pass".to_owned()),
            auth_is_true: false,
        },
        PassThroughEndpoint {
            path: Some("/guarded/pass".to_owned()),
            auth_is_true: true,
        },
    ];
    let mut open = Fixture::new(key(PLAIN));
    open.route = "/custom/pass".to_owned();
    open.settings.pass_through_endpoints = Some(endpoints.clone());
    run_centralized_common_checks(&mut open.input(), &deps(&world, &org))
        .await
        .expect("a pass-through endpoint without auth skips the checks");
    assert!(world.take().is_empty());

    let mut guarded = Fixture::new(key(PLAIN));
    guarded.route = "/guarded/pass".to_owned();
    guarded.settings.pass_through_endpoints = Some(endpoints);
    run_centralized_common_checks(&mut guarded.input(), &deps(&world, &org))
        .await
        .expect("an authenticated pass-through endpoint runs the checks");
    assert!(
        world
            .take()
            .iter()
            .any(|event| event.starts_with("common_checks:"))
    );
}

#[tokio::test]
async fn exact_path_only() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let endpoints = vec![PassThroughEndpoint {
        path: Some("/exact".to_owned()),
        auth_is_true: false,
    }];
    let mut nested = Fixture::new(key(PLAIN));
    nested.route = "/exact/child".to_owned();
    nested.settings.pass_through_endpoints = Some(endpoints.clone());
    run_centralized_common_checks(&mut nested.input(), &deps(&world, &org))
        .await
        .expect("a nested path runs the checks");
    assert!(!world.take().is_empty());

    let mut exact = Fixture::new(key(PLAIN));
    exact.route = "/exact".to_owned();
    exact.settings.pass_through_endpoints = Some(endpoints);
    run_centralized_common_checks(&mut exact.input(), &deps(&world, &org))
        .await
        .expect("the exact path skips the checks");
    assert!(world.take().is_empty());
}

#[tokio::test]
async fn no_auth_dev_skip() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut dev = Fixture::new(key(PLAIN));
    dev.no_auth = CheckSwitch(true);
    run_centralized_common_checks(&mut dev.input(), &deps(&world, &org))
        .await
        .expect("no-auth dev mode skips the checks");
    assert!(world.take().is_empty());

    let mut authenticated = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut authenticated.input(), &deps(&world, &org))
        .await
        .expect("an authenticated proxy runs the checks");
    assert!(!world.take().is_empty());
}

#[tokio::test]
async fn custom_common_off() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut off = Fixture::new(key(PLAIN));
    off.custom_auth = CheckSwitch(true);
    run_centralized_common_checks(&mut off.input(), &deps(&world, &org))
        .await
        .expect("custom auth without the flag skips the checks");
    assert!(world.take().is_empty());

    let mut on = Fixture::new(key(PLAIN));
    on.custom_auth = CheckSwitch(true);
    on.settings.custom_auth_run_common_checks = true;
    run_centralized_common_checks(&mut on.input(), &deps(&world, &org))
        .await
        .expect("the flag runs the checks");
    assert!(!world.take().is_empty());
}

#[tokio::test]
async fn forced_checks_override_skips() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    fixture.force = CheckSwitch(true);
    fixture.no_auth = CheckSwitch(true);
    fixture.custom_auth = CheckSwitch(true);
    fixture.route = "/health/liveness".to_owned();
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("forced checks run past every exemption");
    let events = world.take();
    assert!(
        events
            .iter()
            .any(|event| event.starts_with("common_checks:"))
    );
    assert!(events.contains(&"bind:end_user_id=None".to_owned()));
    assert!(events.contains(&"release".to_owned()));
}

#[tokio::test]
async fn reuse_end_user_id() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"team-1","end_user_id":"eu-existing"}"#,
    ));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a carried end-user id runs the checks");
    let events = world.take();
    assert!(
        !events.contains(&"raw".to_owned()),
        "no second extraction pass"
    );
    assert!(events.contains(&"fetch:end_user:eu-existing".to_owned()));
    assert_eq!(
        fixture.token.view.end_user_id.as_deref(),
        Some("eu-existing")
    );
}

#[tokio::test]
async fn stamp_key_budget_identity() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    world.set_raw(Some("eu-new"));
    world.set_resolved(Some("eu-valid"));
    let mut stamped = Fixture::new(key(
        r#"{"api_key":"sk-test","metadata":{"end_user_budget_id":"bud-1"}}"#,
    ));
    run_centralized_common_checks(&mut stamped.input(), &deps(&world, &org))
        .await
        .expect("the resolved id is stamped when the key names a budget");
    assert_eq!(stamped.token.view.end_user_id.as_deref(), Some("eu-valid"));

    world.take();
    let mut unstamped = Fixture::new(key(r#"{"api_key":"sk-test"}"#));
    run_centralized_common_checks(&mut unstamped.input(), &deps(&world, &org))
        .await
        .expect("the resolved id is not stamped without a key budget");
    assert_eq!(unstamped.token.view.end_user_id, None);
    assert!(
        world
            .take()
            .contains(&"resolve:raw=Some(\"eu-new\"):budget=None".to_owned())
    );
}

#[tokio::test]
async fn concurrent_positional_fetches() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    world.set_barrier(5);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"team-1","user_id":"user-1","project_id":"proj-1","end_user_id":"eu-1"}"#,
    ));
    let outcome = timeout(
        Duration::from_secs(2),
        run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org)),
    )
    .await
    .expect("all five fetches wait on each other, so they run concurrently");
    outcome.expect("the checks pass");
}

#[tokio::test]
async fn dashboard_team_no_read() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"litellm-dashboard","team_blocked":true}"#,
    ));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("the dashboard team uses its token snapshot");
    let events = world.take();
    assert!(!events.contains(&"fetch:team".to_owned()));
    assert!(
        events
            .iter()
            .any(|event| event.contains("team=true:team_blocked=true"))
    );
}

#[tokio::test]
async fn no_user_no_upsert() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut with_user = Fixture::new(key(r#"{"api_key":"sk-test","user_id":"user-1"}"#));
    run_centralized_common_checks(&mut with_user.input(), &deps(&world, &org))
        .await
        .expect("the user lookup runs");
    assert!(
        world
            .take()
            .contains(&"fetch:user:user-1:upsert=false".to_owned())
    );

    let mut keyless = Fixture::new(key(r#"{"api_key":"sk-test","team_id":"team-1"}"#));
    run_centralized_common_checks(&mut keyless.input(), &deps(&world, &org))
        .await
        .expect("a token without a user runs the other slots");
    assert!(
        !world
            .take()
            .iter()
            .any(|event| event.starts_with("fetch:user:"))
    );
}

#[tokio::test]
async fn empty_token_global_spend() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut tokenless = Fixture::new(key(r#"{"user_id":"user-1"}"#));
    run_centralized_common_checks(&mut tokenless.input(), &deps(&world, &org))
        .await
        .expect("the checks read the global spend");
    assert_eq!(world.spend_token().as_deref(), Some(""));

    let mut keyed = Fixture::new(key(PLAIN));
    let hashed = keyed
        .token
        .view
        .token
        .token
        .as_ref()
        .expect("the key fixture carries a hashed token")
        .expose_secret()
        .to_owned();
    run_centralized_common_checks(&mut keyed.input(), &deps(&world, &org))
        .await
        .expect("the checks read the global spend");
    assert_eq!(world.spend_token().as_deref(), Some(hashed.as_str()));
}

#[tokio::test]
async fn first_auth_exception_propagates() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    world.raise("team", proxy("team budget exceeded"));
    world.raise("user", proxy("user budget exceeded"));
    let mut fixture = Fixture::new(key(PLAIN));
    let error = run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect_err("the raised slot propagates");
    assert_eq!(error.to_string(), "team budget exceeded");

    world.raise("user", proxy("user budget exceeded"));
    let mut user_only = Fixture::new(key(PLAIN));
    let user_error = run_centralized_common_checks(&mut user_only.input(), &deps(&world, &org))
        .await
        .expect_err("the user slot's exception propagates");
    assert_eq!(user_error.to_string(), "user budget exceeded");
}

#[tokio::test]
async fn missing_team_keeps_other_context() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"team-1","user_id":"user-1","project_id":"proj-1"}"#,
    ));
    world.set_team(TeamAnswer::Lookup(TeamLookupError::NoDatabase));
    world.set_user(user(r#"{"user_id":"user-1","spend":1.5}"#));
    world.set_project(project(r#"{"project_id":"proj-1","project_alias":"proj"}"#));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a swallowed team failure keeps the user and project rows");
    let events = world.take();
    assert!(
        events.iter().any(|event| event.contains("team=false")
            && event.contains("user=true")
            && event.contains("project=true")),
        "{events:?}"
    );
    assert_eq!(fixture.token.view.project_alias.as_deref(), Some("proj"));
}

#[tokio::test]
async fn token_vouched_team_fallback() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"team-1","team_models":["gpt-4"],"team_blocked":true}"#,
    ));
    world.set_team(TeamAnswer::Lookup(unavailable_team()));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a token carrying a team grant vouches for the unreadable row");
    assert!(
        world
            .take()
            .iter()
            .any(|event| event.contains("team_blocked=true"))
    );
}

#[tokio::test]
async fn rejected_team_fallback() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(r#"{"api_key":"sk-test","team_id":"team-1"}"#));
    world.set_team(TeamAnswer::Lookup(missing_team()));
    let error = run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect_err("a token with no team grant may not vouch");
    assert!(
        error
            .to_string()
            .contains("Team doesn't exist in db. Team=team-1."),
        "{error}"
    );
}

#[tokio::test]
async fn carry_before_org_inheritance() {
    let world = Arc::new(World::default());
    let org = org_lookup_with_store(&world);
    world.set_org_row(organization(
        r#"{"organization_id":"org-1","budget_id":"b1","created_by":"a","updated_by":"a"}"#,
    ));
    world.fail_org_write();
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"team-1","user_id":"user-1","team_models":["gpt-4"]}"#,
    ));
    world.set_team(TeamAnswer::Row(Box::new(cached_team(
        r#"{"team_id":"team-1","max_budget":10,"organization_id":"org-1"}"#,
    ))));
    world.set_user(user(r#"{"user_id":"user-1","max_budget":3}"#));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect_err("the org cache write failure escapes");
    let team_snapshot = fixture
        .token
        .extra
        .team_budget_snapshot
        .as_ref()
        .expect("carry runs before the org inheritance can fail");
    assert_eq!(team_snapshot.max_budget, Some(Decimal::new(10, 0)));
    let user_snapshot = fixture
        .token
        .extra
        .user_budget_snapshot
        .as_ref()
        .expect("the user snapshot is carried too");
    assert_eq!(user_snapshot.max_budget, Some(Decimal::new(3, 0)));
}

#[tokio::test]
async fn snapshot_rebind_preserves_null_and_zero() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    carry_team_and_user(
        &mut fixture.token,
        Some(&team(r#"{"team_id":"team-1","max_budget":99}"#)),
        Some(&user(
            r#"{"user_id":"user-1","max_budget":99,"user_alias":"old"}"#,
        )),
    );
    world.set_team(TeamAnswer::Row(Box::new(cached_team(
        r#"{"team_id":"team-1","max_budget":null}"#,
    ))));
    world.set_user(user(
        r#"{"user_id":"user-1","max_budget":0,"user_alias":null}"#,
    ));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a rebind replaces the old snapshot");
    let team_snapshot = fixture
        .token
        .extra
        .team_budget_snapshot
        .as_ref()
        .expect("the team snapshot is rebound");
    assert_eq!(team_snapshot.max_budget, None);
    let user_snapshot = fixture
        .token
        .extra
        .user_budget_snapshot
        .as_ref()
        .expect("the user snapshot is rebound");
    assert_eq!(user_snapshot.max_budget, Some(Decimal::ZERO));
    assert_eq!(user_snapshot.user_alias, None);
}

#[tokio::test]
async fn absent_entity_keeps_snapshot() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    carry_team_and_user(
        &mut fixture.token,
        Some(&team(r#"{"team_id":"team-1","max_budget":99}"#)),
        Some(&user(r#"{"user_id":"user-1","max_budget":99}"#)),
    );
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("an absent entity leaves the old snapshot untouched");
    let team_snapshot = fixture
        .token
        .extra
        .team_budget_snapshot
        .as_ref()
        .expect("the old team snapshot stays");
    assert_eq!(team_snapshot.max_budget, Some(Decimal::new(99, 0)));
    let user_snapshot = fixture
        .token
        .extra
        .user_budget_snapshot
        .as_ref()
        .expect("the old user snapshot stays");
    assert_eq!(user_snapshot.max_budget, Some(Decimal::new(99, 0)));
}

#[tokio::test]
async fn admin_role_not_demoted() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut promoted = Fixture::new(key(
        r#"{"api_key":"sk-test","user_id":"user-1","user_role":"proxy_admin"}"#,
    ));
    world.set_user(user(
        r#"{"user_id":"user-1","user_role":"internal_user","spend":2.5}"#,
    ));
    run_centralized_common_checks(&mut promoted.input(), &deps(&world, &org))
        .await
        .expect("the admin token passes the checks");
    let events = world.take();
    assert!(
        events.iter().any(
            |event| event.contains("user_role=Some(Some(\"proxy_admin\"))")
                && event.contains("user_spend=Some(2.5)")
                && event.contains("user_id=Some(\"user-1\")")
        ),
        "{events:?}"
    );

    let mut anonymous = Fixture::new(key(r#"{"api_key":"sk-test","user_role":"proxy_admin"}"#));
    run_centralized_common_checks(&mut anonymous.input(), &deps(&world, &org))
        .await
        .expect("the keyless admin token passes the checks");
    let anonymous_events = world.take();
    assert!(
        anonymous_events
            .iter()
            .any(|event| event.contains("user_id=Some(\"default_user_id\")")
                && event.contains("user_spend=Some(0)")),
        "{anonymous_events:?}"
    );
}

#[tokio::test]
async fn project_context_copied() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut found = Fixture::new(key(r#"{"api_key":"sk-test","project_id":"proj-1"}"#));
    world.set_project(project(
        r#"{"project_id":"proj-1","project_alias":"proj","metadata":{"env":"prod"}}"#,
    ));
    run_centralized_common_checks(&mut found.input(), &deps(&world, &org))
        .await
        .expect("the project row is copied to the token");
    assert_eq!(found.token.view.project_alias.as_deref(), Some("proj"));
    assert!(found.token.view.project_metadata.is_some());

    let absent_world = Arc::new(World::default());
    let absent_org = org_lookup(&absent_world);
    let mut absent = Fixture::new(key(r#"{"api_key":"sk-test","project_id":"proj-1"}"#));
    absent.token.view.project_alias = Some("keep".to_owned());
    run_centralized_common_checks(&mut absent.input(), &deps(&absent_world, &absent_org))
        .await
        .expect("an absent project leaves the token alone");
    assert_eq!(absent.token.view.project_alias.as_deref(), Some("keep"));
}

#[tokio::test]
async fn fetched_rows_reach_common_checks() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    world.set_end_user(end_user(
        r#"{"user_id":"eu-1","blocked":false,"spend":1.5}"#,
    ));
    let spend = Decimal::new(125, 1);
    world.set_global_spend(spend);
    let mut fixture = Fixture::new(key(
        r#"{"api_key":"sk-test","team_id":"team-1","user_id":"user-1","end_user_id":"eu-1"}"#,
    ));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("the fetched end user and global spend reach the checks");
    let events = world.take();
    let common = events
        .iter()
        .find(|event| event.starts_with("common_checks:"))
        .expect("the common checks ran");
    assert!(common.contains("end_user_row=Some(\"eu-1\")"), "{common}");
    assert!(
        common.contains(&format!("global_spend=Some({spend:?})")),
        "{common}"
    );
}

#[tokio::test]
async fn custom_budget_overlay() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    world.set_budget(
        serde_json::from_str(r#"{"budget_id":"bud-1","max_budget":50,"tpm_limit":100}"#)
            .expect("the budget fixture decodes"),
    );
    // no end-user row, so the key's own default budget supplies the limits
    let mut custom = Fixture::new(keyed_with_budget());
    custom.token.extra.provenance.authenticated_by_custom_auth = true;
    run_centralized_common_checks(&mut custom.input(), &deps(&world, &org))
        .await
        .expect("the custom-auth token keeps the limits it set");
    assert_eq!(
        custom.token.view.end_user_max_budget,
        Some(Decimal::new(5, 0))
    );
    assert_eq!(custom.token.view.end_user_tpm_limit, Some(100));

    let mut virtual_key = Fixture::new(keyed_with_budget());
    run_centralized_common_checks(&mut virtual_key.input(), &deps(&world, &org))
        .await
        .expect("a virtual key takes the key budget's limits");
    assert_eq!(
        virtual_key.token.view.end_user_max_budget,
        Some(Decimal::new(50, 0))
    );

    let mut no_database = Fixture::new(keyed_with_budget());
    no_database.database = false;
    run_centralized_common_checks(&mut no_database.input(), &deps(&world, &org))
        .await
        .expect("no database leaves the token limits alone");
    assert_eq!(
        no_database.token.view.end_user_max_budget,
        Some(Decimal::new(5, 0))
    );
    assert_eq!(world.budget_calls(), 2);
}

// the key names a default end-user budget and already carries a ceiling of its own
fn keyed_with_budget() -> UserAPIKeyAuth {
    let mut token = key(
        r#"{"api_key":"sk-test","end_user_id":"eu-1","end_user_max_budget":5,"metadata":{"end_user_budget_id":"bud-1"}}"#,
    );
    token.extra.provenance.authenticated_by_custom_auth = false;
    token
}

#[tokio::test]
async fn metadata_preseed_before_header_tags() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("the metadata seed runs before the checks");
    let events = world.take();
    let pre_seed = event_index(&events, |event| event.starts_with("pre_seed:"));
    let tags = event_index(&events, |event| event == "header_tags");
    assert!(pre_seed < tags);
    assert!(fixture.body.contains_key("litellm_metadata"));
    assert!(fixture.body.contains_key("client_tags"));
}

#[tokio::test]
async fn common_policy_order() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("the checked block passes");
    let events = world.take();
    let skip_index = event_index(&events, |event| event == "skip");
    let pre_seed_index = event_index(&events, |event| event.starts_with("pre_seed:"));
    let tags_index = event_index(&events, |event| event == "header_tags");
    let bind_index = event_index(&events, |event| event.starts_with("bind:"));
    let common_index = event_index(&events, |event| event.starts_with("common_checks:"));
    let team_index = event_index(&events, |event| event == "team_model_budget");
    let reservation_index = event_index(&events, |event| event.starts_with("reservation:"));
    assert!(skip_index < pre_seed_index);
    assert!(pre_seed_index < tags_index);
    assert!(tags_index < bind_index);
    assert!(bind_index < common_index);
    assert!(common_index < team_index);
    assert!(team_index < reservation_index);
}

#[tokio::test]
async fn priced_model_checks() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a priced model runs every check");
    let events = world.take();
    assert!(events.contains(&"team_model_budget".to_owned()));
    assert!(
        events
            .iter()
            .any(|event| event == "reservation:skip=false:end_user_id=None")
    );
}

#[tokio::test]
async fn free_model_skips_team_budget() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    world.set_skip(true);
    let mut fixture = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("a free model skips the budget checks");
    let events = world.take();
    assert!(!events.contains(&"team_model_budget".to_owned()));
    assert!(
        events
            .iter()
            .any(|event| event == "reservation:skip=true:end_user_id=None")
    );
}

#[tokio::test]
async fn reservation_after_checks() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut fixture = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut fixture.input(), &deps(&world, &org))
        .await
        .expect("the reservation closes the checked block");
    let events = world.take();
    assert_eq!(events.last().map(String::as_str), Some("release"));
    let reservation = event_index(&events, |event| event.starts_with("reservation:"));
    let release = event_index(&events, |event| event == "release");
    assert!(reservation < release);
}

#[test]
fn slot_failure_display_and_auth_flag() {
    let raised = SlotFailure::Raised(Box::new(proxy("raised by the lookup")));
    assert_eq!(raised.to_string(), "raised by the lookup");
    assert!(raised.is_auth_failure());
    let swallowed = SlotFailure::Swallowed(String::from("a swallowed lookup"));
    assert_eq!(swallowed.to_string(), "a swallowed lookup");
    assert!(!swallowed.is_auth_failure());

    // every HTTP error from the team lookup is re-raised by _safe_fetch, and a plain exception is swallowed
    let missing = TeamSlotFailure::Lookup(Box::new(missing_team()));
    assert_eq!(missing.to_string(), missing_team().to_string());
    assert!(missing.is_auth_failure());
    let unavailable = TeamSlotFailure::Lookup(Box::new(unavailable_team()));
    assert!(unavailable.is_auth_failure());
    let plain = TeamSlotFailure::Lookup(Box::new(TeamLookupError::NoDatabase));
    assert!(!plain.is_auth_failure());
    let team_raised = TeamSlotFailure::Raised(Box::new(proxy("raised by the team lookup")));
    assert_eq!(team_raised.to_string(), "raised by the team lookup");
    assert!(team_raised.is_auth_failure());
}

#[tokio::test]
async fn batch_release_on_each_exit() {
    let world = Arc::new(World::default());
    let org = org_lookup(&world);
    let mut success = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut success.input(), &deps(&world, &org))
        .await
        .expect("the checks pass");
    let success_events = world.take();
    assert!(success_events.contains(&"bind:end_user_id=None".to_owned()));
    assert_eq!(success_events.last().map(String::as_str), Some("release"));

    world.fail_with("common_checks");
    let mut common_failure = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut common_failure.input(), &deps(&world, &org))
        .await
        .expect_err("the check failure escapes");
    let common_events = world.take();
    assert!(common_events.contains(&"bind:end_user_id=None".to_owned()));
    assert_eq!(common_events.last().map(String::as_str), Some("release"));

    world.fail_with("team_model_budget");
    let mut budget_failure = Fixture::new(key(PLAIN));
    run_centralized_common_checks(&mut budget_failure.input(), &deps(&world, &org))
        .await
        .expect_err("the team budget failure escapes");
    let budget_events = world.take();
    assert!(budget_events.contains(&"bind:end_user_id=None".to_owned()));
    assert_eq!(budget_events.last().map(String::as_str), Some("release"));
}
