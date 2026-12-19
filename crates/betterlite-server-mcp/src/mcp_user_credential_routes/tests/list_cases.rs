use axum::http::StatusCode;

use super::support::{
    ADMIN, BYOK_SERVER, Harness, MEMBER, NO_USER, OTHER_SERVER, REGISTRY_SERVER, SourcesAnswer,
    call, context, field_bool, field_is_null, field_text, get, user_list_uri,
};

fn seed_two(harness: &Harness) {
    harness.store().seed_oauth(
        "user-1",
        "srv-byok",
        Some("2026-07-01T00:00:00+00:00"),
        Some("2026-05-01T00:00:00+00:00"),
    );
    harness
        .store()
        .seed_oauth("user-1", "srv-other", None, None);
}

#[tokio::test]
async fn list_without_credentials_skips_the_batch_read() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text(), "[]");
    assert_eq!(harness.journal(), ["list_user_oauth:user-1"]);
    assert_eq!(harness.events_starting("servers:"), 0);
}

#[tokio::test]
async fn list_with_only_orphans_asks_the_batch_for_no_servers() {
    let harness = Harness::new();
    harness
        .store()
        .seed_orphan(Some("2026-07-01T00:00:00+00:00"));
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.text(), "[]");
    assert_eq!(
        harness.journal(),
        ["list_user_oauth:user-1", "servers:", "sources:contexts"]
    );
}

#[tokio::test]
async fn list_resolves_names_from_the_batch_for_an_admin_view() {
    let harness = Harness::new().with_batch(vec![("srv-byok", BYOK_SERVER)]);
    harness.store().seed_oauth(
        "admin-1",
        "srv-byok",
        Some("2026-07-01T00:00:00+00:00"),
        Some("2026-05-01T00:00:00+00:00"),
    );
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(ADMIN))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let items = reply.objects();
    assert_eq!(items.len(), 1);
    assert_eq!(field_text(&items[0], "server_id"), "srv-byok");
    assert_eq!(field_text(&items[0], "server_name"), "Byok Server");
    assert_eq!(field_text(&items[0], "alias"), "byok");
    assert_eq!(field_text(&items[0], "credential_type"), "oauth2");
    assert!(field_bool(&items[0], "has_credential"));
    assert_eq!(
        field_text(&items[0], "expires_at"),
        "2026-07-01T00:00:00+00:00"
    );
    assert_eq!(
        field_text(&items[0], "connected_at"),
        "2026-05-01T00:00:00+00:00"
    );
    assert_eq!(
        harness.journal(),
        ["list_user_oauth:admin-1", "servers:srv-byok"]
    );
    assert_eq!(harness.events_starting("sources:"), 0);
}

#[tokio::test]
async fn list_blanks_names_for_a_server_outside_the_allowed_set() {
    let harness = Harness::new()
        .with_batch(vec![("srv-byok", BYOK_SERVER)])
        .answering_from(SourcesAnswer::Ids(vec![Vec::new()]));
    harness.store().seed_oauth("user-1", "srv-byok", None, None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let items = reply.objects();
    assert_eq!(items.len(), 1);
    assert_eq!(field_text(&items[0], "server_id"), "srv-byok");
    assert!(field_is_null(&items[0], "server_name"));
    assert!(field_is_null(&items[0], "alias"));
    assert_eq!(
        harness.journal(),
        [
            "list_user_oauth:user-1",
            "servers:srv-byok",
            "sources:contexts",
            "sources:allowed"
        ]
    );
}

#[tokio::test]
async fn list_unions_the_allowed_ids_of_every_auth_context() {
    let harness = Harness::new()
        .with_batch(vec![("srv-byok", BYOK_SERVER), ("srv-other", OTHER_SERVER)])
        .answering_from(SourcesAnswer::Ids(vec![
            vec!["srv-byok"],
            vec!["srv-other"],
        ]));
    seed_two(&harness);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    let items = reply.objects();
    assert_eq!(items.len(), 2);
    assert_eq!(field_text(&items[0], "server_name"), "Byok Server");
    assert_eq!(field_text(&items[1], "server_name"), "Other Server");
    assert_eq!(harness.events_starting("sources:allowed"), 2);
}

#[tokio::test]
async fn list_hides_a_server_whose_union_misses_it() {
    let harness = Harness::new()
        .with_batch(vec![("srv-byok", BYOK_SERVER), ("srv-other", OTHER_SERVER)])
        .answering_from(SourcesAnswer::Ids(vec![
            vec!["srv-other"],
            vec!["srv-other"],
        ]));
    seed_two(&harness);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    let items = reply.objects();
    assert!(field_is_null(&items[0], "server_name"));
    assert_eq!(field_text(&items[1], "server_name"), "Other Server");
}

#[tokio::test]
async fn list_resolves_a_registry_server_when_the_batch_misses() {
    let harness = Harness::new()
        .with_batch(Vec::new())
        .with_registry_servers(vec![REGISTRY_SERVER]);
    harness.store().seed_oauth("admin-1", "srv-reg", None, None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(ADMIN))),
    )
    .await;
    let items = reply.objects();
    assert_eq!(items.len(), 1);
    assert_eq!(field_text(&items[0], "server_id"), "srv-reg");
    assert_eq!(field_text(&items[0], "server_name"), "Registry Server");
    assert_eq!(field_text(&items[0], "alias"), "reg-alias");
    assert_eq!(
        harness.journal(),
        ["list_user_oauth:admin-1", "servers:srv-reg"]
    );
}

#[tokio::test]
async fn list_keeps_an_unresolvable_server_with_null_names() {
    let harness = Harness::new().with_batch(Vec::new());
    harness
        .store()
        .seed_oauth("admin-1", "srv-ghost", None, None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(ADMIN))),
    )
    .await;
    let items = reply.objects();
    assert_eq!(items.len(), 1);
    assert_eq!(field_text(&items[0], "server_id"), "srv-ghost");
    assert!(field_is_null(&items[0], "server_name"));
}

#[tokio::test]
async fn list_skips_rows_without_a_server_id() {
    let harness = Harness::new().with_batch(vec![("srv-byok", BYOK_SERVER)]);
    harness
        .store()
        .seed_oauth("admin-1", "srv-byok", None, None);
    harness.store().seed_orphan(None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(ADMIN))),
    )
    .await;
    let items = reply.objects();
    assert_eq!(items.len(), 1);
    assert_eq!(field_text(&items[0], "server_id"), "srv-byok");
}

#[tokio::test]
async fn list_a_batch_failure_is_a_500() {
    let harness = Harness::new().failing_batch();
    harness.store().seed_oauth("user-1", "srv-byok", None, None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        harness.journal(),
        ["list_user_oauth:user-1", "servers:srv-byok"]
    );
}

#[tokio::test]
async fn list_a_sources_failure_is_a_500() {
    let harness = Harness::new()
        .with_batch(vec![("srv-byok", BYOK_SERVER)])
        .answering_from(SourcesAnswer::Fails);
    harness.store().seed_oauth("user-1", "srv-byok", None, None);
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        harness.journal(),
        [
            "list_user_oauth:user-1",
            "servers:srv-byok",
            "sources:contexts",
            "sources:allowed"
        ]
    );
}

#[tokio::test]
async fn list_without_a_user_id_is_a_400() {
    let harness = Harness::new();
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(NO_USER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some("User ID not found in token")
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn list_without_a_database_is_a_500() {
    let harness = Harness::new().without_database();
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.detail().get("error").map(String::as_str),
        Some("Database not connected. Connect a database to your proxy")
    );
    assert!(harness.journal().is_empty());
}

#[tokio::test]
async fn list_a_failing_read_is_a_500() {
    let harness = Harness::new();
    harness.store().fail_lists();
    let reply = call(
        harness.router(),
        get(&user_list_uri(), Some(&context(MEMBER))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(harness.journal(), ["list_user_oauth:user-1"]);
}
