#![cfg(test)]

use betterlite_db::model_secrets::ModelSecretsError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use super::super::error::ModelTeamAssignmentError;
use super::super::patch::update_db_model;
use super::super::types::{PreparedUpdate, StoredDeployment, UpdateDeployment};
use super::support::{
    MergeSources as Fixture, amount, number, object, opened, sealed, stored, text,
};

fn decode(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the stored blob decodes")
}

async fn updated(
    fixture: &Fixture,
    db_model: &StoredDeployment,
    patch: &UpdateDeployment,
) -> PreparedUpdate {
    update_db_model(db_model, patch, &fixture.sources())
        .await
        .expect("the patch merges")
}

fn split(update: &PreparedUpdate) -> (JsonObject, JsonObject) {
    (decode(&update.litellm_params), decode(&update.model_info))
}

fn empty_patch() -> UpdateDeployment {
    UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: None,
        blocked: None,
    }
}

fn params_patch(entries: Vec<(&str, Json)>) -> UpdateDeployment {
    let mut patch = empty_patch();
    patch.litellm_params = Some(object(entries));
    patch
}

fn info_patch(entries: Vec<(&str, Json)>) -> UpdateDeployment {
    let mut patch = empty_patch();
    patch.model_info = Some(object(entries));
    patch
}

fn float(value: f64) -> Json {
    amount(serde_json::Number::from_f64(value).expect("the float parses"))
}

fn jev_transport(base: Option<&str>, key: Option<&str>, model: &str) -> Json {
    let mut entries = vec![("model", text(model))];
    if let Some(base_url) = base {
        entries.push(("api_base", text(base_url)));
    }
    if let Some(api_key) = key {
        entries.push(("api_key", text(api_key)));
    }
    Json::Object(object(vec![
        ("classifier_type", text("jev")),
        ("jev_classifier_config", Json::Object(object(entries))),
    ]))
}

#[tokio::test]
async fn omitted_secret() {
    let fixture = Fixture::new();
    let old_key = sealed("sk-old");
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![
            ("model", text(&sealed("openai/gpt-4o"))),
            ("api_key", text(&old_key)),
        ]),
        object(vec![]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &params_patch(vec![("model", text("openai/gpt-4o"))]),
    )
    .await;
    let (params, _info) = split(&update);
    assert_eq!(params.get("api_key"), Some(&text(&old_key)));
    assert_eq!(
        opened(&old_key).as_deref(),
        Some("sk-old"),
        "the stored secret stays openable"
    );
}

#[tokio::test]
async fn supplied_string_encrypted() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![("model", text(&sealed("openai/gpt-4o")))]),
        object(vec![]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &params_patch(vec![("api_key", text("sk-new"))]),
    )
    .await;
    let (params, _info) = split(&update);
    let Some(Json::Text(sealed_key)) = params.get("api_key") else {
        panic!("the supplied secret is stored as text");
    };
    assert_ne!(sealed_key, "sk-new");
    assert_eq!(opened(sealed_key).as_deref(), Some("sk-new"));
}

#[tokio::test]
async fn non_string_param() {
    let fixture = Fixture::new();
    let db_model = stored("model-1", "gpt-4o", object(vec![]), object(vec![]));
    let update = updated(
        &fixture,
        &db_model,
        &params_patch(vec![("timeout", number(30)), ("stream", Json::Bool(true))]),
    )
    .await;
    let (params, _info) = split(&update);
    assert_eq!(params.get("timeout"), Some(&number(30)));
    assert_eq!(params.get("stream"), Some(&Json::Bool(true)));
}

#[tokio::test]
async fn encryption_failure() {
    let fixture = Fixture::failing();
    let db_model = stored("model-1", "gpt-4o", object(vec![]), object(vec![]));
    let error = update_db_model(
        &db_model,
        &params_patch(vec![("api_key", text("sk-new"))]),
        &fixture.sources(),
    )
    .await
    .expect_err("a failed encryption stops the patch");
    assert!(matches!(
        error,
        ModelTeamAssignmentError::Secrets(ModelSecretsError::Encryption { key, .. })
            if key == "api_key"
    ));
}

#[tokio::test]
async fn complexity_config_merge() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![(
            "complexity_router_config",
            jev_transport(Some("https://base"), Some("secret"), "old"),
        )]),
        object(vec![]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &params_patch(vec![(
            "complexity_router_config",
            jev_transport(None, None, "new"),
        )]),
    )
    .await;
    let (params, _info) = split(&update);
    let Some(Json::Object(config)) = params.get("complexity_router_config") else {
        panic!("the config stays an object");
    };
    let Some(Json::Object(transport)) = config.get("jev_classifier_config") else {
        panic!("the transport stays an object");
    };
    assert_eq!(transport.get("api_base"), Some(&text("https://base")));
    assert_eq!(transport.get("api_key"), Some(&text("secret")));
    assert_eq!(transport.get("model"), Some(&text("new")));
}

#[tokio::test]
async fn empty_name_preserved() {
    let fixture = Fixture::new();
    let db_model = stored("model-1", "stored-name", object(vec![]), object(vec![]));
    let empty = UpdateDeployment {
        model_name: Some(String::new()),
        litellm_params: None,
        model_info: None,
        blocked: None,
    };
    let empty_update = updated(&fixture, &db_model, &empty).await;
    assert_eq!(empty_update.model_name, "stored-name");
    let renamed = UpdateDeployment {
        model_name: Some(String::from("new-name")),
        litellm_params: None,
        model_info: None,
        blocked: None,
    };
    let renamed_update = updated(&fixture, &db_model, &renamed).await;
    assert_eq!(renamed_update.model_name, "new-name");
    let omitted = updated(&fixture, &db_model, &UpdateDeployment::default()).await;
    assert_eq!(omitted.model_name, "stored-name");
}

fn cost_map_fixture() -> Fixture {
    let mut fixture = Fixture::new();
    fixture.live.entries.insert(
        String::from("gpt-4o"),
        object(vec![("input_cost_per_token", number(5))]),
    );
    fixture
}

#[tokio::test]
async fn stale_cost_map_echo() {
    let fixture = cost_map_fixture();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![("model", text("gpt-4o"))]),
        object(vec![
            ("input_cost_per_token", number(3)),
            ("custom", text("keep")),
        ]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &info_patch(vec![
            ("key", text("k")),
            ("input_cost_per_token", number(5)),
        ]),
    )
    .await;
    let (_params, info) = split(&update);
    assert!(!info.contains_key("input_cost_per_token"));
    assert_eq!(info.get("key"), Some(&text("k")));
    assert_eq!(info.get("custom"), Some(&text("keep")));
}

#[tokio::test]
async fn edited_pricing_retained() {
    let fixture = cost_map_fixture();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![("model", text("gpt-4o"))]),
        object(vec![("input_cost_per_token", number(3))]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &info_patch(vec![
            ("key", text("k")),
            ("input_cost_per_token", number(6)),
        ]),
    )
    .await;
    let (_params, info) = split(&update);
    assert_eq!(info.get("input_cost_per_token"), Some(&number(3)));
    assert_eq!(info.get("key"), Some(&text("k")));
}

#[tokio::test]
async fn clear_credential() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![
            ("model", text("m")),
            ("litellm_credential_name", text("cred")),
        ]),
        object(vec![("litellm_credential_name", text("cred"))]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &params_patch(vec![
            ("model", text("m")),
            ("litellm_credential_name", Json::Null),
        ]),
    )
    .await;
    let (params, info) = split(&update);
    assert!(!params.contains_key("litellm_credential_name"));
    assert!(!info.contains_key("litellm_credential_name"));
    let Some(Json::Text(model)) = params.get("model") else {
        panic!("the model stays sealed text");
    };
    assert_eq!(opened(model).as_deref(), Some("m"));
}

#[tokio::test]
async fn clear_mirrored_prices_after_merge() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![
            ("model", text("m")),
            ("input_cost_per_token", float(0.5)),
        ]),
        object(vec![("input_cost_per_token", float(0.5))]),
    );
    let from_params = updated(
        &fixture,
        &db_model,
        &params_patch(vec![("input_cost_per_token", Json::Null)]),
    )
    .await;
    let (params_via_params, info_via_params) = split(&from_params);
    assert!(!params_via_params.contains_key("input_cost_per_token"));
    assert!(!info_via_params.contains_key("input_cost_per_token"));
    assert_eq!(params_via_params.get("model"), Some(&text("m")));

    let from_info = updated(
        &fixture,
        &db_model,
        &info_patch(vec![("input_cost_per_token", Json::Null)]),
    )
    .await;
    let (params_via_info, info_via_info) = split(&from_info);
    assert!(!params_via_info.contains_key("input_cost_per_token"));
    assert!(!info_via_info.contains_key("input_cost_per_token"));
}

#[tokio::test]
async fn clear_compression() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![
            ("auto_router_model_compression", Json::Bool(true)),
            ("auto_router_routing_compression", Json::Bool(true)),
        ]),
        object(vec![]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &params_patch(vec![("auto_router_model_compression", Json::Null)]),
    )
    .await;
    let (params, _info) = split(&update);
    assert!(!params.contains_key("auto_router_model_compression"));
    assert_eq!(
        params.get("auto_router_routing_compression"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn protected_team_id_null() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "gpt-4o",
        object(vec![]),
        object(vec![
            ("team_id", text("team-1")),
            ("access_groups", Json::List(vec![text("group-1")])),
        ]),
    );
    let update = updated(
        &fixture,
        &db_model,
        &info_patch(vec![("team_id", Json::Null), ("access_groups", Json::Null)]),
    )
    .await;
    let (_params, info) = split(&update);
    assert_eq!(info.get("team_id"), Some(&text("team-1")));
    assert_eq!(
        info.get("access_groups"),
        Some(&Json::List(vec![text("group-1")]))
    );
}

fn ptu_info() -> JsonObject {
    object(vec![
        ("team_id", text("team-1")),
        ("ptu_count", number(2)),
        ("cost_per_ptu_per_hour", float(0.5)),
        ("ptu_effective_from", text("2025-01-01T00:00:00Z")),
    ])
}

#[tokio::test]
async fn ptu_clear_and_reprice() {
    let fixture = Fixture::new();
    let db_model = stored(
        "model-1",
        "model_name_team-1_old",
        object(vec![("model", text("m"))]),
        ptu_info(),
    );
    let mut patch = info_patch(vec![
        ("ptu_count", Json::Null),
        ("cost_per_ptu_per_hour", Json::Null),
    ]);
    patch.litellm_params = Some(object(vec![("input_cost_per_token", float(0.5))]));
    let update = updated(&fixture, &db_model, &patch).await;
    let (params, info) = split(&update);
    assert!(!info.contains_key("ptu_count"));
    assert!(!info.contains_key("cost_per_ptu_per_hour"));
    assert_eq!(params.get("input_cost_per_token"), Some(&float(0.5)));
}

#[tokio::test]
async fn leaving_ptu_releases_written_zeros() {
    let fixture = Fixture::new();
    let zeroed = stored(
        "model-2",
        "model_name_team-1_zero",
        object(vec![("input_cost_per_token", float(0.0))]),
        object(vec![
            ("team_id", text("team-1")),
            ("ptu_count", number(2)),
            ("cost_per_ptu_per_hour", float(0.5)),
            ("ptu_effective_from", text("2025-01-01T00:00:00Z")),
            ("input_cost_per_token", float(0.0)),
            ("tiered_pricing", Json::List(vec![])),
        ]),
    );
    let update = updated(
        &fixture,
        &zeroed,
        &info_patch(vec![
            ("ptu_count", Json::Null),
            ("cost_per_ptu_per_hour", Json::Null),
        ]),
    )
    .await;
    let (params, info) = split(&update);
    assert!(!params.contains_key("input_cost_per_token"));
    assert!(!info.contains_key("input_cost_per_token"));
    assert!(!info.contains_key("tiered_pricing"));
}

#[tokio::test]
async fn datetime_iso() {
    let fixture = Fixture::new();
    let db_model = stored("model-1", "gpt-4o", object(vec![]), object(vec![]));
    let update = updated(
        &fixture,
        &db_model,
        &info_patch(vec![
            ("created_at", text("2025-01-01")),
            ("ptu_effective_from", text("2025-01-01 00:00:00+00:00")),
        ]),
    )
    .await;
    let (_params, info) = split(&update);
    assert_eq!(info.get("created_at"), Some(&text("2025-01-01T00:00:00")));
    assert_eq!(
        info.get("ptu_effective_from"),
        Some(&text("2025-01-01T00:00:00+00:00"))
    );
}

#[tokio::test]
async fn blocked_omitted_or_false() {
    let fixture = Fixture::new();
    let db_model = stored("model-1", "gpt-4o", object(vec![]), object(vec![]));
    let omitted = updated(&fixture, &db_model, &UpdateDeployment::default()).await;
    assert_eq!(omitted.blocked, None);
    assert_eq!(omitted.model_name, "gpt-4o");
    let unblocked = UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: None,
        blocked: Some(false),
    };
    let unblocked_update = updated(&fixture, &db_model, &unblocked).await;
    assert_eq!(unblocked_update.blocked, Some(false));
    let shown = UpdateDeployment {
        model_name: None,
        litellm_params: None,
        model_info: None,
        blocked: Some(true),
    };
    let shown_update = updated(&fixture, &db_model, &shown).await;
    assert_eq!(shown_update.blocked, Some(true));
}
