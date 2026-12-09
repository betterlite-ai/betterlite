use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use uuid::Uuid;

use super::support::{budget_settings, defaults, fields, number, text};
use crate::user_fields::new_user::update_internal_new_user_params;

#[test]
fn new_id_absent_vs_null() {
    let settings = Settings::default();

    let mut absent = fields(&[("user_email", text("a@example.com"))]);
    update_internal_new_user_params(&settings, None, &mut absent, None);
    assert!(!absent.contains_key("user_id"));

    let mut explicit_null = fields(&[("user_id", JsonData::Null)]);
    update_internal_new_user_params(&settings, None, &mut explicit_null, None);
    match explicit_null.get("user_id") {
        Some(JsonData::String(generated)) => {
            Uuid::parse_str(generated).unwrap();
        }
        other => panic!("expected a generated user_id, found {other:?}"),
    }

    let mut given = fields(&[("user_id", text("given-user"))]);
    update_internal_new_user_params(&settings, None, &mut given, None);
    assert_eq!(given.get("user_id"), Some(&text("given-user")));
}

#[test]
fn auto_key_exact_false() {
    let settings = Settings::default();

    let mut disabled = fields(&[("auto_create_key", JsonData::Bool(false))]);
    update_internal_new_user_params(&settings, None, &mut disabled, None);
    assert_eq!(disabled.get("table_name"), Some(&text("user")));
    assert!(!disabled.contains_key("auto_create_key"));

    let mut enabled = fields(&[("auto_create_key", JsonData::Bool(true))]);
    update_internal_new_user_params(&settings, None, &mut enabled, None);
    assert!(!enabled.contains_key("table_name"));
    assert!(!enabled.contains_key("auto_create_key"));

    let mut zero = fields(&[("auto_create_key", number(0.0))]);
    update_internal_new_user_params(&settings, None, &mut zero, None);
    assert!(!zero.contains_key("table_name"));
    assert!(!zero.contains_key("auto_create_key"));

    let mut absent = fields(&[("user_alias", text("kept"))]);
    update_internal_new_user_params(&settings, None, &mut absent, None);
    assert!(!absent.contains_key("table_name"));
}

#[test]
fn defaults_skip_admin() {
    let settings = Settings::default();
    let params = defaults(&[
        ("models", JsonData::Array(vec![text("gpt-4o")])),
        ("user_email", text("default@example.com")),
    ]);

    let mut admin = fields(&[("user_role", text("proxy_admin"))]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut admin,
        Some(UserRole::ProxyAdmin),
    );
    assert!(!admin.contains_key("models"));
    assert!(!admin.contains_key("user_email"));

    let mut viewer = fields(&[("user_role", text("internal_user_viewer"))]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut viewer,
        Some(UserRole::InternalUserViewer),
    );
    assert_eq!(
        viewer.get("models"),
        Some(&JsonData::Array(vec![text("gpt-4o")]))
    );

    let mut without_role = fields(&[("user_alias", text("kept"))]);
    update_internal_new_user_params(&settings, Some(&params), &mut without_role, None);
    assert_eq!(
        without_role.get("user_email"),
        Some(&text("default@example.com"))
    );
}

#[test]
fn defaults_null_and_empty_models() {
    let settings = Settings::default();
    let params = defaults(&[
        ("models", JsonData::Array(vec![text("gpt-4o")])),
        ("user_email", text("default@example.com")),
    ]);

    let mut empty_models = fields(&[("models", JsonData::Array(Vec::new()))]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut empty_models,
        Some(UserRole::InternalUser),
    );
    assert_eq!(
        empty_models.get("models"),
        Some(&JsonData::Array(vec![text("gpt-4o")]))
    );

    let mut null_models = fields(&[("models", JsonData::Null)]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut null_models,
        Some(UserRole::InternalUser),
    );
    assert_eq!(
        null_models.get("models"),
        Some(&JsonData::Array(vec![text("gpt-4o")]))
    );

    let mut kept_models = fields(&[("models", JsonData::Array(vec![text("kept-model")]))]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut kept_models,
        Some(UserRole::InternalUser),
    );
    assert_eq!(
        kept_models.get("models"),
        Some(&JsonData::Array(vec![text("kept-model")]))
    );

    let mut missing = fields(&[("user_email", JsonData::Null)]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut missing,
        Some(UserRole::InternalUser),
    );
    assert_eq!(
        missing.get("user_email"),
        Some(&text("default@example.com"))
    );
}

#[test]
fn defaults_preserve_falsey() {
    let settings = Settings::default();
    let params = defaults(&[
        ("max_budget", number(9.0)),
        ("metadata", JsonData::Bool(true)),
        ("user_alias", text("default-alias")),
        ("available_teams", JsonData::Array(vec![text("team-a")])),
    ]);

    let mut data = fields(&[
        ("max_budget", number(0.0)),
        ("metadata", JsonData::Bool(false)),
        ("user_alias", text("")),
    ]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut data,
        Some(UserRole::InternalUser),
    );
    assert_eq!(data.get("max_budget"), Some(&number(0.0)));
    assert_eq!(data.get("metadata"), Some(&JsonData::Bool(false)));
    assert_eq!(data.get("user_alias"), Some(&text("")));
    assert!(!data.contains_key("available_teams"));

    let empty_defaults = defaults(&[]);
    update_internal_new_user_params(
        &settings,
        Some(&empty_defaults),
        &mut data,
        Some(UserRole::InternalUser),
    );
    assert_eq!(data.get("max_budget"), Some(&number(0.0)));
}

#[test]
fn internal_role_budget_defaults() {
    let configured = budget_settings(Some(20.0), Some("30d"));
    let params = defaults(&[]);

    let mut missing = fields(&[("user_role", text("internal_user"))]);
    update_internal_new_user_params(
        &configured,
        Some(&params),
        &mut missing,
        Some(UserRole::InternalUser),
    );
    assert_eq!(missing.get("max_budget"), Some(&number(20.0)));
    assert_eq!(missing.get("budget_duration"), Some(&text("30d")));

    let mut nulls = fields(&[
        ("max_budget", JsonData::Null),
        ("budget_duration", JsonData::Null),
    ]);
    update_internal_new_user_params(
        &configured,
        Some(&params),
        &mut nulls,
        Some(UserRole::InternalUser),
    );
    assert_eq!(nulls.get("max_budget"), Some(&number(20.0)));
    assert_eq!(nulls.get("budget_duration"), Some(&text("30d")));

    let mut explicit = fields(&[("max_budget", number(0.0)), ("budget_duration", text(""))]);
    update_internal_new_user_params(
        &configured,
        Some(&params),
        &mut explicit,
        Some(UserRole::InternalUser),
    );
    assert_eq!(explicit.get("max_budget"), Some(&number(0.0)));
    assert_eq!(explicit.get("budget_duration"), Some(&text("")));

    let mut viewer = fields(&[("user_role", text("internal_user_viewer"))]);
    update_internal_new_user_params(
        &configured,
        Some(&params),
        &mut viewer,
        Some(UserRole::InternalUserViewer),
    );
    assert!(!viewer.contains_key("max_budget"));
    assert!(!viewer.contains_key("budget_duration"));

    let unconfigured = Settings::default();
    let mut empty_globals = fields(&[("user_role", text("internal_user"))]);
    update_internal_new_user_params(
        &unconfigured,
        Some(&params),
        &mut empty_globals,
        Some(UserRole::InternalUser),
    );
    assert!(!empty_globals.contains_key("max_budget"));
    assert!(!empty_globals.contains_key("budget_duration"));
}

#[test]
fn teams_removed_last() {
    let settings = Settings::default();

    let mut supplied = fields(&[("teams", JsonData::Array(vec![text("team-a")]))]);
    update_internal_new_user_params(&settings, None, &mut supplied, None);
    assert!(!supplied.contains_key("teams"));

    let params = defaults(&[
        ("teams", JsonData::Array(vec![text("default-team")])),
        ("models", JsonData::Array(vec![text("gpt-4o")])),
    ]);
    let mut filled = fields(&[("teams", JsonData::Null)]);
    update_internal_new_user_params(
        &settings,
        Some(&params),
        &mut filled,
        Some(UserRole::InternalUser),
    );
    assert!(!filled.contains_key("teams"));
    assert_eq!(
        filled.get("models"),
        Some(&JsonData::Array(vec![text("gpt-4o")]))
    );
}
