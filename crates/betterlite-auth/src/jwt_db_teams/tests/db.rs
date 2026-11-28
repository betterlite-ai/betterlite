use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::{
    Memberships, Script, context, lookup, membership_lookup, open_registry, rendered, settings,
    settings_with, team,
};

use crate::auth_model_patterns::decision::ModelAccessContext;
use crate::auth_team_lookup::lookup::TeamLookup;
use crate::jwt_db_teams::ResolvedTeam;
use crate::jwt_db_teams::db_fallback::{
    DbFallbackContext, DbFallbackRequest, resolve_db_team_fallback,
};
use crate::jwt_db_teams::error::DbTeamsError;
use crate::jwt_db_teams::settings::DbTeamSettings;
use crate::membership_load::MembershipLookup;
use crate::pass_through_registry::PassThroughRegistry;

const ROUTE: &str = "/v1/chat/completions";
const TEAM_A: &str = r#"{"team_id": "team-a", "models": ["model-a"]}"#;
const TEAM_B: &str = r#"{"team_id": "team-b", "models": ["model-b"]}"#;
const TEAM_C: &str = r#"{"team_id": "team-c", "models": ["model-a"]}"#;

fn teams(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn request<'request>(
    ids: &'request [String],
    model: Option<&'request str>,
    route: &'request str,
) -> DbFallbackRequest<'request> {
    DbFallbackRequest {
        user_teams: ids,
        user_id: Some("user-1"),
        requested_model: model,
        route,
        request_method: Some("POST"),
        team_id_upsert: false,
        enforce_team_based_model_access: false,
    }
}

fn enforced<'request>(
    ids: &'request [String],
    model: Option<&'request str>,
    route: &'request str,
) -> DbFallbackRequest<'request> {
    DbFallbackRequest {
        enforce_team_based_model_access: true,
        ..request(ids, model, route)
    }
}

fn deps<'context>(
    lookup: &'context TeamLookup,
    memberships: &'context MembershipLookup,
    models: &'context ModelAccessContext<'context>,
    registry: &'context PassThroughRegistry,
    settings: &'context DbTeamSettings,
) -> DbFallbackContext<'context> {
    DbFallbackContext {
        lookup,
        memberships,
        models,
        registry,
        settings,
    }
}

async fn run(
    lookup: &TeamLookup,
    members: &Arc<Memberships>,
    call: &DbFallbackRequest<'_>,
) -> Result<ResolvedTeam, DbTeamsError> {
    let memberships = membership_lookup(members, true);
    let aliases = BTreeMap::new();
    let models = context(&aliases);
    let registry = open_registry();
    let team_settings = settings();
    let deps = deps(lookup, &memberships, &models, &registry, &team_settings);
    resolve_db_team_fallback(call, &deps).await
}

#[tokio::test]
async fn db_team_order_and_first_usable() {
    let script = Arc::new(Script::new().with_team(TEAM_B).with_team(TEAM_C));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    members.member("user-1", "team-b");
    let ids = teams(&["team-a", "team-b", "team-c"]);
    let resolved = run(&lookup, &members, &request(&ids, None, ROUTE))
        .await
        .expect("the second candidate is usable");
    assert_eq!(resolved.team_id.as_deref(), Some("team-b"));
    assert_eq!(resolved.team, Some(team(TEAM_B)));
    assert_eq!(script.events(), vec!["team team-a", "team team-b"]);
    assert_eq!(
        members.calls(),
        vec![("user-1".to_owned(), "team-b".to_owned())]
    );
}

#[tokio::test]
async fn db_http_skip_proxy_model_skip() {
    let script = Arc::new(
        Script::new()
            .with_raw("team-bad", r#"{"team_id": 5}"#)
            .with_team(TEAM_B)
            .with_team(TEAM_C),
    );
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    members.member("user-1", "team-c");
    let ids = teams(&["team-bad", "team-b", "team-c"]);
    let resolved = run(&lookup, &members, &request(&ids, Some("model-a"), ROUTE))
        .await
        .expect("the third candidate grants the model");
    assert_eq!(resolved.team_id.as_deref(), Some("team-c"));
    assert_eq!(resolved.team, Some(team(TEAM_C)));
    assert_eq!(
        script.events(),
        vec!["team team-bad", "team team-b", "team team-c"]
    );
    assert_eq!(
        members.calls(),
        vec![("user-1".to_owned(), "team-c".to_owned())]
    );
}

#[tokio::test]
async fn db_other_errors_propagate() {
    let script = Arc::new(Script::new().with_team(TEAM_B));
    let members = Memberships::new();
    let ids = teams(&["team-b"]);

    let no_db_lookup = lookup(&script, false);
    let lookup_error = run(&no_db_lookup, &members, &request(&ids, None, ROUTE))
        .await
        .expect_err("a plain lookup failure escapes the scan");
    let (lookup_status, lookup_type, lookup_message) = rendered(lookup_error);
    assert_eq!(lookup_status, 401);
    assert_eq!(lookup_type, "auth_error");
    assert!(
        lookup_message.contains("No DB Connected"),
        "{lookup_message}"
    );

    let lookup = lookup(&script, true);
    let memberships = membership_lookup(&members, true);
    let aliases = BTreeMap::new();
    let mut models = context(&aliases);
    models.max_recurse_depth = 0;
    let registry = open_registry();
    let team_settings = settings();
    let deps = deps(&lookup, &memberships, &models, &registry, &team_settings);
    let call = request(&ids, Some("model-b"), ROUTE);
    let model_error = resolve_db_team_fallback(&call, &deps)
        .await
        .expect_err("a non-Proxy model failure escapes");
    let (model_status, _, model_message) = rendered(model_error);
    assert_eq!(model_status, 401);
    assert!(
        model_message.contains("max fallback depth exceeded"),
        "{model_message}"
    );
    assert!(members.calls().is_empty());
}

#[tokio::test]
async fn model_check_before_route_reject() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    let memberships = membership_lookup(&members, true);
    let aliases = BTreeMap::new();
    let mut models = context(&aliases);
    models.max_recurse_depth = 0;
    let registry = open_registry();
    let team_settings = settings_with(false, &["/key/info"]);
    let deps = deps(&lookup, &memberships, &models, &registry, &team_settings);
    let ids = teams(&["team-a"]);
    let call = request(&ids, Some("model-a"), "/team/info");
    let error = resolve_db_team_fallback(&call, &deps)
        .await
        .expect_err("the model check runs before the route rejection");
    let (status, _, message) = rendered(error);
    assert_eq!(status, 401);
    assert!(message.contains("max fallback depth exceeded"), "{message}");
    assert!(members.calls().is_empty());
}

#[tokio::test]
async fn db_no_candidates_optional_empty() {
    let script = Arc::new(Script::new());
    let lookup = lookup(&script, true);
    let members = Memberships::new();

    let none: Vec<String> = Vec::new();
    let empty = run(&lookup, &members, &request(&none, Some("model-a"), ROUTE))
        .await
        .expect("no enforcement returns the empty tuple");
    assert_eq!(empty, ResolvedTeam::default());

    let ids = teams(&["team-a"]);
    let skipped = run(&lookup, &members, &request(&ids, None, ROUTE))
        .await
        .expect("a skipped candidate returns the empty tuple");
    assert_eq!(skipped, ResolvedTeam::default());
    assert_eq!(script.events(), vec!["team team-a"]);
    assert!(members.calls().is_empty());

    // a falsey model never runs the model check, so the loaded candidate stays usable
    let model_script = Arc::new(Script::new().with_team(TEAM_C));
    let model_lookup = lookup(&model_script, true);
    let model_ids = teams(&["team-c"]);
    let resolved = run(
        &model_lookup,
        &members,
        &request(&model_ids, Some(""), ROUTE),
    )
    .await
    .expect("an empty model skips the check");
    assert_eq!(resolved.team_id.as_deref(), Some("team-c"));
}

#[tokio::test]
async fn db_enforced_no_membership_message() {
    let empty_script = Arc::new(Script::new());
    let empty_members = Memberships::new();
    let empty_lookup = lookup(&empty_script, true);
    let none: Vec<String> = Vec::new();
    let empty_error = run(&empty_lookup, &empty_members, &enforced(&none, None, ROUTE))
        .await
        .expect_err("an empty membership list is denied");
    let (empty_status, empty_type, empty_message) = rendered(empty_error);
    assert_eq!(empty_status, 403);
    assert_eq!(empty_type, "auth_error");
    assert_eq!(
        empty_message,
        "User is not a member of any team. Add the user to a team via the LiteLLM UI or API."
    );

    let absent_script = Arc::new(Script::new());
    let absent_members = Memberships::new();
    let absent_lookup = lookup(&absent_script, true);
    let ids = teams(&["team-a"]);
    let absent_error = run(
        &absent_lookup,
        &absent_members,
        &enforced(&ids, Some("model-a"), ROUTE),
    )
    .await
    .expect_err("an unresolved candidate answers the not-a-member message");
    let (absent_status, _, absent_message) = rendered(absent_error);
    assert_eq!(absent_status, 403);
    assert_eq!(
        absent_message,
        "User is not a member of any team. Add the user to a team via the LiteLLM UI or API."
    );
}

#[tokio::test]
async fn db_enforced_model_message_even_for_route_denial() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let members = Memberships::new();
    let memberships = membership_lookup(&members, true);
    let aliases = BTreeMap::new();
    let models = context(&aliases);
    let registry = open_registry();
    let team_settings = settings_with(false, &["/key/info"]);
    let deps = deps(&lookup, &memberships, &models, &registry, &team_settings);
    let ids = teams(&["team-a"]);
    let call = enforced(&ids, Some("model-a"), "/team/info");
    let error = resolve_db_team_fallback(&call, &deps)
        .await
        .expect_err("a resolved candidate answers the model message");
    let (status, error_type, message) = rendered(error);
    assert_eq!(status, 403);
    assert_eq!(error_type, "auth_error");
    assert_eq!(
        message,
        "No team you are a member of has access to the requested model: model-a. Check `/models` to see the models available to you."
    );
    assert!(members.calls().is_empty());

    // an empty model is falsey, so the enforcement answer stays the not-a-member message
    let empty_model_error =
        resolve_db_team_fallback(&enforced(&ids, Some(""), "/team/info"), &deps)
            .await
            .expect_err("an empty model answers the not-a-member message");
    let (empty_status, _, empty_message) = rendered(empty_model_error);
    assert_eq!(empty_status, 403);
    assert_eq!(
        empty_message,
        "User is not a member of any team. Add the user to a team via the LiteLLM UI or API."
    );
}
