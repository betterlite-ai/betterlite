use super::*;

use axum::http::StatusCode;
use betterlite_auth::auth_context_sources::claude::RoutingNames;
use betterlite_router::deployment_identity::spec::DeploymentSpec;

use crate::model_listing::access::KeyModelFields;
use crate::model_listing::listing_view::{
    AnthropicView, RetrieveTarget, RowOptions, TeamNames, admin_models, anthropic_listing,
    key_aliases, listing_rows, retrieve_target,
};

struct NoRoutes;

impl RoutingNames for NoRoutes {
    fn contains(&self, _name: &str) -> bool {
        false
    }
}

fn team_deployment(internal: &str, team_id: &str, public: &str) -> DeploymentSpec {
    DeploymentSpec {
        model_name: internal.to_owned(),
        litellm_params: object(vec![("model", text("openai/gpt-4o"))]),
        model_info: object(vec![
            ("team_id", text(team_id)),
            ("team_public_model_name", text(public)),
        ]),
        extra: JsonObject::new(),
    }
}

fn caller_fields(fields: &str) -> KeyModelFields {
    KeyModelFields::from_key(&key(fields)).expect("the key fields read")
}

#[test]
fn the_admin_branch_lists_every_router_name_and_the_groups_it_was_asked_for() {
    let mut router = FakeRouter::default().with_model_names(&["first", "second", "first"]);
    router
        .access_groups
        .insert("shared".to_owned(), strings(&["first", "second"]));
    let access = FakeAccess::default();
    let credentials = CredentialSnapshot::default();
    let sources = listing_sources(Some(&router), &access, &NoProviders, &credentials);
    let mut flags = listing_flags();
    assert_eq!(
        admin_models(&sources, flags).expect("the names list"),
        strings(&["first", "second"])
    );
    flags.groups.include = true;
    flags.infer_model_from_keys = true;
    assert_eq!(
        admin_models(&sources, flags).expect("the names list"),
        strings(&["first", "second", "shared"])
    );
    flags.groups.only = true;
    assert_eq!(
        admin_models(&sources, flags).expect("the groups list"),
        strings(&["shared"])
    );
}

#[test]
fn the_admin_branch_without_a_router_lists_nothing() {
    let access = FakeAccess::default();
    let credentials = CredentialSnapshot::default();
    let sources = listing_sources(None, &access, &NoProviders, &credentials);
    let names = admin_models(&sources, listing_flags()).expect("the names list");
    assert!(names.is_empty());
}

#[test]
fn each_row_carries_its_response_id_and_the_provider() {
    let cost_map = FakeCostMap::default();
    let groups = ExpectedGroups::default();
    let sources = info_sources(None, &cost_map, None, &groups);
    let entries = vec![
        ("public".to_owned(), "model_name_t1_public".to_owned()),
        ("plain".to_owned(), "plain".to_owned()),
    ];
    let options = RowOptions {
        include_metadata: false,
        fallback_type: None,
        provider: "azure",
    };
    let rows = listing_rows(&entries, options, &sources).expect("the rows build");
    let listed: Vec<(&str, &str)> = rows
        .iter()
        .map(|row| (row.id.as_str(), row.owned_by.as_str()))
        .collect();
    assert_eq!(listed, [("public", "azure"), ("plain", "azure")]);
}

#[test]
fn an_unknown_fallback_type_fails_every_listing_with_metadata() {
    let cost_map = FakeCostMap::default();
    let groups = ExpectedGroups::default();
    let sources = info_sources(None, &cost_map, None, &groups);
    let options = RowOptions {
        include_metadata: true,
        fallback_type: Some("bogus"),
        provider: "openai",
    };
    let entries = vec![("first".to_owned(), "first".to_owned())];
    let error = listing_rows(&entries, options, &sources).expect_err("bogus is refused");
    assert_eq!(error.status(), StatusCode::BAD_REQUEST);
}

#[test]
fn team_aliases_count_only_for_the_key_team() {
    let fields = caller_fields(
        r#"{"team_id": "t1", "aliases": {"mine": "first"}, "team_model_aliases": {"ours": "second"}}"#,
    );
    let globals = BTreeMap::new();
    let own_team = key_aliases(&fields, Some("t1"), &globals);
    assert_eq!(own_team.own.len(), 2);
    assert!(own_team.own.iter().any(|map| map.contains_key("ours")));
    let other_team = key_aliases(&fields, Some("t2"), &globals);
    assert_eq!(other_team.own.len(), 1);
    assert!(other_team.own.iter().all(|map| !map.contains_key("ours")));
}

#[test]
fn a_key_alias_retrieves_its_target_under_the_alias() {
    let fields = caller_fields(r#"{"aliases": {"mine": "first"}}"#);
    let aliases = key_aliases(&fields, None, &BTreeMap::new());
    let teams = TeamNames {
        deployments: &[],
        enabled: true,
    };
    let available = strings(&["first"]);
    let target = retrieve_target("mine", &available, &BTreeSet::new(), &aliases, teams)
        .expect("the alias resolves");
    assert_eq!(
        target,
        RetrieveTarget {
            resolved: "first".to_owned(),
            response_id: "mine".to_owned(),
        }
    );
}

#[test]
fn a_team_public_name_retrieves_the_internal_deployment() {
    let deployments = [team_deployment("model_name_t1_abc", "t1", "gpt-team")];
    let available = strings(&["model_name_t1_abc"]);
    let aliases = key_aliases(&KeyModelFields::default(), None, &BTreeMap::new());
    let enabled = TeamNames {
        deployments: &deployments,
        enabled: true,
    };
    let target = retrieve_target("gpt-team", &available, &BTreeSet::new(), &aliases, enabled)
        .expect("the public name resolves");
    assert_eq!(target.resolved, "model_name_t1_abc");
    assert_eq!(target.response_id, "gpt-team");
    let disabled = TeamNames {
        deployments: &deployments,
        enabled: false,
    };
    let error = retrieve_target("gpt-team", &available, &BTreeSet::new(), &aliases, disabled)
        .expect_err("without the flag the public name is unknown");
    assert_eq!(error.status(), StatusCode::NOT_FOUND);
}

#[test]
fn an_undiscoverable_name_stays_retrievable_but_leaves_the_alias_guard() {
    let fields = caller_fields(r#"{"aliases": {"hidden": "first"}}"#);
    let aliases = key_aliases(&fields, None, &BTreeMap::new());
    let teams = TeamNames {
        deployments: &[],
        enabled: true,
    };
    let available = strings(&["first", "hidden"]);
    let listed = retrieve_target("hidden", &available, &BTreeSet::new(), &aliases, teams)
        .expect("a listed name keeps its own row");
    assert_eq!(listed.resolved, "hidden");
    let undiscoverable = BTreeSet::from(["hidden".to_owned()]);
    let via_alias = retrieve_target("hidden", &available, &undiscoverable, &aliases, teams)
        .expect("the alias resolves");
    assert_eq!(via_alias.resolved, "first");
}

#[test]
fn the_anthropic_listing_names_rows_by_their_display_names() {
    let cost_map = FakeCostMap::default();
    let groups = ExpectedGroups::default();
    let sources = info_sources(None, &cost_map, None, &groups);
    let entries = vec![
        ("first".to_owned(), "first".to_owned()),
        ("second".to_owned(), "second".to_owned()),
    ];
    let options = RowOptions {
        include_metadata: false,
        fallback_type: None,
        provider: "openai",
    };
    let rows = listing_rows(&entries, options, &sources).expect("the rows build");
    let display_names = BTreeMap::from([("first".to_owned(), "First Model".to_owned())]);
    let view = AnthropicView {
        display_names: &display_names,
        headers: &BTreeMap::new(),
        routing_names: &NoRoutes,
        created_at: "2023-02-28T19:56:42Z",
    };
    let listed = anthropic_listing(&rows, &view);
    let names: Vec<(&str, &str)> = listed
        .data
        .iter()
        .map(|entry| (entry.id.as_str(), entry.display_name.as_str()))
        .collect();
    assert_eq!(names, [("first", "First Model"), ("second", "second")]);
    assert_eq!(listed.first_id.as_deref(), Some("first"));
    assert_eq!(listed.last_id.as_deref(), Some("second"));
}
