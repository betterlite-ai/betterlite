use betterlite_auth::pass_through_registry::PassThroughRouteType;
use betterlite_models::decisions::Json;
use rust_decimal::Decimal;

use crate::app::pass_through::configured::matching::RouteMatch;
use crate::passthrough::route_registration::SharedPassThroughRoutes;

use super::support;

fn found_id(
    routes: &SharedPassThroughRoutes,
    path: &str,
    method: &str,
    rest: Option<&str>,
) -> String {
    let RouteMatch::Found { entry, subpath } = support::matched(routes, path, method) else {
        panic!("{path} {method} does not reach a registered entry");
    };
    assert_eq!(subpath.as_deref(), rest);
    entry.metadata.endpoint_id
}

#[test]
fn an_exact_route_serves_only_its_own_path() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert_eq!(found_id(&routes, "/relay", "GET", None), "endpoint");
    assert!(matches!(
        support::matched(&routes, "/relay/a", "GET"),
        RouteMatch::Missing
    ));
    assert!(matches!(
        support::matched(&routes, "/relayx", "GET"),
        RouteMatch::Missing
    ));
}

#[test]
fn a_subpath_route_serves_its_path_with_a_slash_and_any_rest() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Subpath,
    );
    assert_eq!(
        found_id(&routes, "/relay/a/b", "GET", Some("a/b")),
        "endpoint"
    );
    assert_eq!(found_id(&routes, "/relay/", "GET", Some("")), "endpoint");
    assert!(matches!(
        support::matched(&routes, "/relay", "GET"),
        RouteMatch::Missing
    ));
}

#[test]
fn exact_and_subpath_routes_serve_their_own_forms() {
    let routes = support::shared();
    let mut exact_spec = support::spec("/relay", &["GET"]);
    exact_spec.id = "exact";
    support::install(&routes, exact_spec, PassThroughRouteType::Exact);
    let mut subpath_spec = support::spec("/relay", &["GET"]);
    subpath_spec.id = "subpath";
    support::install(&routes, subpath_spec, PassThroughRouteType::Subpath);
    assert_eq!(found_id(&routes, "/relay", "GET", None), "exact");
    assert_eq!(found_id(&routes, "/relay/x", "GET", Some("x")), "subpath");
    assert_eq!(found_id(&routes, "/relay/", "GET", Some("")), "subpath");
}

#[test]
fn the_first_installed_route_wins_over_a_later_overlap() {
    let routes = support::shared();
    let mut deep = support::spec("/relay/a", &["GET"]);
    deep.id = "deep";
    support::install(&routes, deep, PassThroughRouteType::Subpath);
    let mut shallow = support::spec("/relay", &["GET"]);
    shallow.id = "shallow";
    support::install(&routes, shallow, PassThroughRouteType::Subpath);
    assert_eq!(found_id(&routes, "/relay/a/b", "GET", Some("b")), "deep");
}

#[test]
fn an_earlier_route_stays_ahead_whatever_its_specificity() {
    let routes = support::shared();
    let mut shallow = support::spec("/relay", &["GET"]);
    shallow.id = "shallow";
    support::install(&routes, shallow, PassThroughRouteType::Subpath);
    let mut deep = support::spec("/relay/a", &["GET"]);
    deep.id = "deep";
    support::install(&routes, deep, PassThroughRouteType::Subpath);
    assert_eq!(
        found_id(&routes, "/relay/a/b", "GET", Some("a/b")),
        "shallow"
    );
}

#[test]
fn a_later_full_match_wins_over_an_earlier_partial() {
    let routes = support::shared();
    let mut post = support::spec("/relay", &["POST"]);
    post.id = "post";
    support::install(&routes, post, PassThroughRouteType::Exact);
    let mut get = support::spec("/relay", &["GET"]);
    get.id = "get";
    support::install(&routes, get, PassThroughRouteType::Exact);
    assert_eq!(found_id(&routes, "/relay", "GET", None), "get");
}

#[test]
fn a_path_match_without_the_method_answers_wrong_method_and_allow() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["POST"]),
        PassThroughRouteType::Exact,
    );
    let RouteMatch::WrongMethod { allow } = support::matched(&routes, "/relay", "GET") else {
        panic!("the path matched and the method did not");
    };
    assert_eq!(allow, vec!["POST".to_owned()]);
}

#[test]
fn allow_lists_the_first_path_matching_route_only() {
    let routes = support::shared();
    let mut first = support::spec("/relay", &["GET"]);
    first.id = "first";
    support::install(&routes, first, PassThroughRouteType::Exact);
    let mut second = support::spec("/relay", &["POST"]);
    second.id = "second";
    support::install(&routes, second, PassThroughRouteType::Exact);
    let RouteMatch::WrongMethod { allow } = support::matched(&routes, "/relay", "PUT") else {
        panic!("both routes matched the path and neither the method");
    };
    assert_eq!(allow, vec!["GET".to_owned(), "HEAD".to_owned()]);
}

#[test]
fn a_lowercase_configured_method_matches_and_the_registry_rejects_the_uppercase_one() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["get"]),
        PassThroughRouteType::Exact,
    );
    let RouteMatch::UnregisteredMethod { method, path } =
        support::matched(&routes, "/relay", "GET")
    else {
        panic!("the route matched and the registry compares the stored method");
    };
    assert_eq!(method, "GET");
    assert_eq!(path, "/relay");
}

#[test]
fn head_reaches_a_get_route_as_a_registry_miss() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    let RouteMatch::UnregisteredMethod { method, .. } = support::matched(&routes, "/relay", "HEAD")
    else {
        panic!("Starlette adds HEAD to a GET route");
    };
    assert_eq!(method, "HEAD");
}

#[test]
fn a_lowercase_request_method_is_only_a_partial_match() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert!(matches!(
        support::matched(&routes, "/relay", "get"),
        RouteMatch::WrongMethod { .. }
    ));
}

#[test]
fn the_registry_root_path_is_stripped_before_matching() {
    let routes = support::shared();
    support::set_root_path(&routes, "/api");
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert_eq!(found_id(&routes, "/api/relay", "GET", None), "endpoint");
}

#[test]
fn a_path_outside_the_root_path_is_matched_raw() {
    let routes = support::shared();
    support::set_root_path(&routes, "/api");
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert_eq!(found_id(&routes, "/relay", "GET", None), "endpoint");
}

#[test]
fn a_configured_path_that_repeats_the_root_path_does_not_match() {
    let routes = support::shared();
    support::set_root_path(&routes, "/api");
    support::install(
        &routes,
        support::spec("/api/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert!(matches!(
        support::matched(&routes, "/api/relay", "GET"),
        RouteMatch::Missing
    ));
}

#[test]
fn a_deleted_exact_route_names_its_configured_path() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::remove(&routes, "endpoint");
    let RouteMatch::Unregistered { endpoint } = support::matched(&routes, "/relay", "GET") else {
        panic!("the table route outlives the registry entry");
    };
    assert_eq!(endpoint, "/relay");
}

#[test]
fn a_deleted_subpath_route_names_its_configured_path() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Subpath,
    );
    support::remove(&routes, "endpoint");
    let RouteMatch::Unregistered { endpoint } = support::matched(&routes, "/relay/a/b", "GET")
    else {
        panic!("the table route outlives the registry entry");
    };
    assert_eq!(endpoint, "/relay");
}

#[test]
fn narrowed_methods_answer_unregistered_method_with_the_request_path() {
    let routes = support::shared();
    let mut wide = support::spec("/relay", &["GET", "POST"]);
    wide.id = "narrow";
    support::install(&routes, wide, PassThroughRouteType::Subpath);
    support::remove(&routes, "narrow");
    let mut narrow = support::spec("/relay", &["POST"]);
    narrow.id = "narrow";
    support::install(&routes, narrow, PassThroughRouteType::Subpath);
    let RouteMatch::UnregisteredMethod { method, path } =
        support::matched(&routes, "/relay/a", "GET")
    else {
        panic!("the table keeps the wider route while the registry narrowed");
    };
    assert_eq!(method, "GET");
    assert_eq!(path, "/relay/a");
}

#[test]
fn a_mapped_prefix_without_a_registration_is_unregistered() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/bedrock/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::remove(&routes, "endpoint");
    let RouteMatch::Unregistered { endpoint } = support::matched(&routes, "/bedrock/relay", "GET")
    else {
        panic!("the mapped prefix says registered and the registry holds no entry");
    };
    assert_eq!(endpoint, "/bedrock/relay");
}

#[test]
fn the_registry_first_entry_supplies_the_params() {
    let routes = support::shared();
    let mut first = support::spec("/relay", &["GET"]);
    first.id = "first";
    support::install(&routes, first, PassThroughRouteType::Exact);
    let mut second = support::spec("/relay", &["GET"]);
    second.id = "second";
    second.params = support::params("https://second.example");
    support::install(&routes, second, PassThroughRouteType::Exact);
    let RouteMatch::Found { entry, .. } = support::matched(&routes, "/relay", "GET") else {
        panic!("the path is registered");
    };
    assert_eq!(entry.metadata.endpoint_id, "first");
    assert_eq!(entry.params.target, support::TARGET);
}

#[test]
fn the_entry_carries_the_stored_params() {
    let routes = support::shared();
    support::install(&routes, support::stored_spec(), PassThroughRouteType::Exact);
    let RouteMatch::Found { entry, .. } = support::matched(&routes, "/relay", "POST") else {
        panic!("the route is registered");
    };
    let entry_params = entry.params;
    assert_eq!(entry_params.target, "https://upstream.example/v1");
    assert_eq!(
        entry_params
            .custom_headers
            .as_ref()
            .and_then(|headers| headers.get("x-api-key")),
        Some(&Json::Text("secret".to_owned()))
    );
    assert_eq!(entry_params.forward_headers, Some(true));
    assert_eq!(entry_params.merge_query_params, Some(true));
    assert_eq!(entry_params.timeout, Some(2.5_f64));
}

#[test]
fn the_entry_carries_the_stored_query_defaults_cost_guardrails_and_config_path() {
    let routes = support::shared();
    support::install(&routes, support::stored_spec(), PassThroughRouteType::Exact);
    let RouteMatch::Found { entry, .. } = support::matched(&routes, "/relay", "POST") else {
        panic!("the route is registered");
    };
    let entry_params = entry.params;
    assert_eq!(
        entry_params
            .default_query_params
            .as_ref()
            .and_then(|query| query.get("api-version")),
        Some(&Json::Text("2024-10-01".to_owned()))
    );
    assert_eq!(entry_params.cost_per_request, Some(Decimal::from(7_i32)));
    assert_eq!(
        entry_params.guardrails,
        Some(support::json_object(r#"{"pii": true}"#))
    );
    assert_eq!(
        entry_params.config_file_path.as_deref(),
        Some("/etc/litellm/config.yaml")
    );
}

#[test]
fn a_template_path_is_matched_literally() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay/{id}", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert_eq!(found_id(&routes, "/relay/{id}", "GET", None), "endpoint");
    assert!(matches!(
        support::matched(&routes, "/relay/x", "GET"),
        RouteMatch::Missing
    ));
}

#[test]
fn a_percent_encoded_path_is_matched_raw() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    assert!(matches!(
        support::matched(&routes, "/rel%61y", "GET"),
        RouteMatch::Missing
    ));
}

#[test]
fn a_registration_without_stored_params_is_unregistered() {
    let routes = support::shared();
    support::install(
        &routes,
        support::spec("/relay", &["GET"]),
        PassThroughRouteType::Exact,
    );
    support::forget_params(&routes);
    let RouteMatch::Unregistered { endpoint } = support::matched(&routes, "/relay", "GET") else {
        panic!("the params B3616 stored are gone");
    };
    assert_eq!(endpoint, "/relay");
}
