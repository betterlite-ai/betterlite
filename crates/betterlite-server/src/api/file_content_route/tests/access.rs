use std::collections::BTreeMap;

use betterlite_auth::auth_model_patterns::view::ModelAccessView as _;
use betterlite_config::loader::ConfigLoader;
use betterlite_core::api::file_credentials::catalog::DeploymentRow;

use super::support;
use crate::state::entity_model_access::content::view::access_view;

#[test]
fn catalog_view_preserves_team_membership_and_alias_visibility() {
    let config = ConfigLoader { lookup: BTreeMap::new() }
        .load("router_settings:\n  model_group_alias:\n    visible: shared\n    hidden: {model: shared, hidden: true}\n")
        .unwrap();
    let mut catalog = support::Catalog::default();
    catalog.rows = vec![
        DeploymentRow {
            model_name: String::from("shared"),
            model_info: support::object(r#"{"access_groups":["public"]}"#),
        },
        DeploymentRow {
            model_name: String::from("private"),
            model_info: support::object(
                r#"{"access_groups":["files"],"team_id":"team","team_public_model_name":"chat"}"#,
            ),
        },
    ];
    let view = access_view(Some(&catalog), &config).unwrap();
    assert_eq!(view.model_names(), ["visible", "shared"]);
    assert!(view.has_deployment("private"));
    assert_eq!(
        view.model_group_alias_target("hidden").as_deref(),
        Some("shared")
    );
    assert_eq!(
        view.access_groups("chat", Some("team"))["files"],
        ["private"]
    );
    assert!(view.access_groups("chat", Some("other")).is_empty());
}

#[rstest::rstest]
#[case::absent("{}")]
#[case::null(r#"{"access_groups":null,"team_id":null,"team_public_model_name":null}"#)]
#[case::empty(r#"{"access_groups":[]}"#)]
#[test]
fn catalog_view_defaults_missing_groups(#[case] info: &str) {
    let mut catalog = support::Catalog::default();
    catalog.rows.push(DeploymentRow {
        model_name: String::from("chat"),
        model_info: support::object(info),
    });
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let view = access_view(Some(&catalog), &config).unwrap();
    assert_eq!(view.model_names(), ["chat"]);
    assert!(view.access_groups("chat", None).is_empty());
    assert!(
        !access_view::<support::Catalog>(None, &config)
            .unwrap()
            .has_deployment("chat")
    );
}

#[test]
fn malformed_catalog_groups_fail_closed() {
    let mut catalog = support::Catalog::default();
    catalog.rows.push(DeploymentRow {
        model_name: String::from("chat"),
        model_info: support::object(r#"{"access_groups":"files"}"#),
    });
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let error = access_view(Some(&catalog), &config).unwrap_err();
    assert_eq!(error.code, "500");
    assert_eq!(error.error_type, "internal_server_error");
}
