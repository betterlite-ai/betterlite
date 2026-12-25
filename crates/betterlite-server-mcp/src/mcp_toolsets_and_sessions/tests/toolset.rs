#![cfg(test)]

use axum::http::StatusCode;
use betterlite_config::sections::mcp_toolset_storage::table::Patch;
use betterlite_config::sections::mcp_toolset_storage::{MCPToolset, MCPToolsetTool};
use rstest::rstest;

use super::support::{
    ADMIN_KEY, CreateBehavior, DeleteBehavior, GetBehavior, HEADER_ADMIN_KEY, NO_USER_KEY, Reply,
    TEAM_HEADER_ADMIN_KEY, TestIssue, ToolsetFixture, UpdateBehavior, VIEWER_EMPTY_PERMISSION_KEY,
    VIEWER_NO_TOOLSETS_PERMISSION_KEY, VIEWER_NULL_PERMISSION_KEY, VIEWER_PERMISSION_KEY, admin,
    call, context, delete, get, no_role, post, put, send, stored_toolset, user, viewer,
    with_changed_by,
};
use crate::mcp_toolsets_and_sessions::DATABASE_MESSAGE;
use crate::mcp_toolsets_and_sessions::error::{
    CREATE_FORBIDDEN, DELETE_FORBIDDEN, DETAIL_FORBIDDEN, UNAVAILABLE_MESSAGE, UPDATE_FORBIDDEN,
};
use betterlite_server_base::auth_context::AuthContext;

const TOOLSET_URI: &str = "/v1/mcp/toolset";
const DETAIL_URI: &str = "/v1/mcp/toolset/test-toolset-1";
const CREATE_BODY: &str = r#"{"toolset_name":"test-tools","description":"a toolset","tools":[{"server_id":"test-srv-1","tool_name":"search"}]}"#;
const MINIMAL_CREATE_BODY: &str = r#"{"toolset_name":"test-tools"}"#;
const UPDATE_BODY: &str = r#"{"toolset_id":"test-toolset-1","description":"updated"}"#;

#[rstest]
#[case::viewer(Some(viewer()))]
#[case::user(Some(user()))]
#[case::no_role(Some(no_role()))]
#[case::anonymous(None)]
#[tokio::test]
async fn toolset_post_admin_only_403(#[case] caller: Option<AuthContext>) {
    let fixture = ToolsetFixture::new();
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, caller.as_ref(), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail()["error"], CREATE_FORBIDDEN);
    assert!(fixture.store().created().is_empty());
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn toolset_post_duplicate_409() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::Duplicate);
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CONFLICT);
    assert_eq!(
        reply.detail()["error"],
        "A toolset named 'test-tools' already exists."
    );
    assert_eq!(fixture.store().created().len(), 1);
    assert!(
        fixture
            .journal()
            .iter()
            .all(|event| event != "cache.invalidate:*")
    );
}

#[tokio::test]
async fn toolset_get_grant_filtered() {
    let fixture = ToolsetFixture::new();
    fixture.store().seed(stored_toolset("toolset-a", "alpha"));
    fixture.store().seed(stored_toolset("toolset-b", "beta"));
    fixture.store().seed(stored_toolset("toolset-c", "gamma"));
    let none_granted = call(fixture.router(), get(TOOLSET_URI, Some(&user()))).await;
    assert_eq!(none_granted.status(), StatusCode::OK);
    assert!(none_granted.json::<Vec<MCPToolset>>().is_empty());
    assert!(fixture.store().listed().is_empty());
    assert_eq!(fixture.journal(), vec![String::from("grants")]);
    fixture.grants().grant(&["toolset-b", "toolset-a"]);
    let granted = call(fixture.router(), get(TOOLSET_URI, Some(&user()))).await;
    assert_eq!(granted.status(), StatusCode::OK);
    let ids: Vec<String> = granted
        .json::<Vec<MCPToolset>>()
        .into_iter()
        .map(|toolset| toolset.toolset_id)
        .collect();
    assert_eq!(
        ids,
        vec![String::from("toolset-a"), String::from("toolset-b")]
    );
    assert_eq!(
        fixture.store().listed(),
        vec![Some(vec![
            String::from("toolset-a"),
            String::from("toolset-b")
        ])]
    );
    let all = call(fixture.router(), get(TOOLSET_URI, Some(&viewer()))).await;
    assert_eq!(all.status(), StatusCode::OK);
    assert_eq!(all.json::<Vec<MCPToolset>>().len(), 3);
    assert_eq!(fixture.store().listed().last(), Some(&None));
}

#[tokio::test]
async fn toolset_get_admin_view_object_permission() {
    let fixture = ToolsetFixture::new();
    fixture.store().seed(stored_toolset("toolset-a", "alpha"));
    fixture.store().seed(stored_toolset("toolset-b", "beta"));
    fixture.store().seed(stored_toolset("toolset-c", "gamma"));
    let filtered = call(
        fixture.router(),
        get(TOOLSET_URI, Some(&context(VIEWER_PERMISSION_KEY))),
    )
    .await;
    assert_eq!(filtered.status(), StatusCode::OK);
    assert_eq!(filtered.json::<Vec<MCPToolset>>().len(), 2);
    assert_eq!(
        fixture.store().listed().last(),
        Some(&Some(vec![
            String::from("toolset-b"),
            String::from("toolset-a")
        ]))
    );
}

#[rstest]
#[case::null_permission(VIEWER_NULL_PERMISSION_KEY, None, 3)]
#[case::missing_toolsets(VIEWER_NO_TOOLSETS_PERMISSION_KEY, None, 3)]
#[case::full_admin(ADMIN_KEY, None, 3)]
#[case::empty_permission(VIEWER_EMPTY_PERMISSION_KEY, Some(Vec::new()), 0)]
#[tokio::test]
async fn toolset_get_admin_view_permission_lists(
    #[case] key: &str,
    #[case] listed: Option<Vec<String>>,
    #[case] expected_len: usize,
) {
    let fixture = ToolsetFixture::new();
    fixture.store().seed(stored_toolset("toolset-a", "alpha"));
    fixture.store().seed(stored_toolset("toolset-b", "beta"));
    fixture.store().seed(stored_toolset("toolset-c", "gamma"));
    let reply = call(fixture.router(), get(TOOLSET_URI, Some(&context(key)))).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.json::<Vec<MCPToolset>>().len(), expected_len);
    assert_eq!(fixture.store().listed().last(), Some(&listed));
}

#[tokio::test]
async fn toolset_detail_not_found_404() {
    let fixture = ToolsetFixture::new();
    let reply = call(fixture.router(), get(DETAIL_URI, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail()["error"],
        "Toolset 'test-toolset-1' not found."
    );
    assert_eq!(
        fixture.journal(),
        vec![String::from("store.get:test-toolset-1")]
    );
}

#[tokio::test]
async fn toolset_detail_access_denied_403() {
    let fixture = ToolsetFixture::new();
    fixture
        .store()
        .seed(stored_toolset("test-toolset-1", "test-tools"));
    let denied = call(fixture.router(), get(DETAIL_URI, Some(&user()))).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(denied.detail()["error"], DETAIL_FORBIDDEN);
    assert_eq!(fixture.journal(), vec![String::from("grants")]);
    fixture.grants().grant(&["test-toolset-1"]);
    let granted = call(fixture.router(), get(DETAIL_URI, Some(&user()))).await;
    assert_eq!(granted.status(), StatusCode::OK);
    assert_eq!(granted.json::<MCPToolset>().toolset_id, "test-toolset-1");
}

#[tokio::test]
async fn toolset_detail_admin_view_reads_any_toolset() {
    let fixture = ToolsetFixture::new();
    fixture
        .store()
        .seed(stored_toolset("test-toolset-1", "test-tools"));
    let reply = call(
        fixture.router(),
        get(DETAIL_URI, Some(&context(VIEWER_PERMISSION_KEY))),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.json::<MCPToolset>().toolset_name, "test-tools");
    assert_eq!(
        fixture.journal(),
        vec![String::from("store.get:test-toolset-1")]
    );
}

#[rstest]
#[case::viewer(Some(viewer()))]
#[case::user(Some(user()))]
#[case::no_role(Some(no_role()))]
#[case::anonymous(None)]
#[tokio::test]
async fn toolset_put_admin_only_403(#[case] caller: Option<AuthContext>) {
    let fixture = ToolsetFixture::new();
    let reply = call(
        fixture.router(),
        put(TOOLSET_URI, caller.as_ref(), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail()["error"], UPDATE_FORBIDDEN);
    assert!(fixture.store().updated().is_empty());
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn toolset_put_not_found_404() {
    let fixture = ToolsetFixture::new();
    fixture.store().update_with(UpdateBehavior::Missing);
    let reply = call(
        fixture.router(),
        put(TOOLSET_URI, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail()["error"],
        "Toolset 'test-toolset-1' not found."
    );
    assert_eq!(
        fixture.store().updated()[0].data.toolset_id,
        "test-toolset-1"
    );
    assert_eq!(
        fixture.journal(),
        vec![String::from("store.update:test-toolset-1")]
    );
}

#[rstest]
#[case::absent_name(UPDATE_BODY, "A toolset with that name already exists.")]
#[case::named_body(
    r#"{"toolset_id":"test-toolset-1","toolset_name":"other"}"#,
    "A toolset named 'other' already exists."
)]
#[case::null_name(
    r#"{"toolset_id":"test-toolset-1","toolset_name":null}"#,
    "A toolset with that name already exists."
)]
#[case::empty_name(
    r#"{"toolset_id":"test-toolset-1","toolset_name":""}"#,
    "A toolset named '' already exists."
)]
#[tokio::test]
async fn toolset_put_duplicate_409(#[case] body: &str, #[case] message: &str) {
    let fixture = ToolsetFixture::new();
    fixture.store().update_with(UpdateBehavior::Duplicate);
    let reply = call(fixture.router(), put(TOOLSET_URI, Some(&admin()), body)).await;
    assert_eq!(reply.status(), StatusCode::CONFLICT);
    assert_eq!(reply.detail()["error"], message);
}

#[rstest]
#[case::viewer(Some(viewer()))]
#[case::user(Some(user()))]
#[case::no_role(Some(no_role()))]
#[case::anonymous(None)]
#[tokio::test]
async fn toolset_delete_admin_only_403(#[case] caller: Option<AuthContext>) {
    let fixture = ToolsetFixture::new();
    fixture
        .store()
        .seed(stored_toolset("test-toolset-1", "test-tools"));
    let reply = call(fixture.router(), delete(DETAIL_URI, caller.as_ref())).await;
    assert_eq!(reply.status(), StatusCode::FORBIDDEN);
    assert_eq!(reply.detail()["error"], DELETE_FORBIDDEN);
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn toolset_delete_not_found_404() {
    let fixture = ToolsetFixture::new();
    fixture.store().delete_with(DeleteBehavior::Missing);
    let reply = call(fixture.router(), delete(DETAIL_URI, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        reply.detail()["error"],
        "Toolset 'test-toolset-1' not found."
    );
    assert_eq!(
        fixture.journal(),
        vec![String::from("store.delete:test-toolset-1")]
    );
}

#[tokio::test]
async fn toolset_post_creates_toolset_201() {
    let fixture = ToolsetFixture::new();
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let toolset: MCPToolset = reply.json();
    assert_eq!(toolset.toolset_id, "test-toolset-1");
    assert_eq!(toolset.toolset_name, "test-tools");
    assert_eq!(toolset.description.as_deref(), Some("a toolset"));
    assert_eq!(
        toolset.tools,
        vec![MCPToolsetTool {
            server_id: String::from("test-srv-1"),
            tool_name: String::from("search"),
        }]
    );
    let created = fixture.store().created();
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].data.toolset_name, "test-tools");
    assert_eq!(created[0].touched_by, "test-admin");
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.create"),
            String::from("cache.invalidate:*")
        ]
    );
}

#[rstest]
#[case::metadata_allows(HEADER_ADMIN_KEY, Some("actor-x"), "actor-x")]
#[case::team_metadata_allows(TEAM_HEADER_ADMIN_KEY, Some("actor-x"), "actor-x")]
#[case::key_without_permission(ADMIN_KEY, Some("actor-x"), "test-admin")]
#[case::no_header(ADMIN_KEY, None, "test-admin")]
#[case::empty_header(HEADER_ADMIN_KEY, Some(""), "test-admin")]
#[case::no_user_id(NO_USER_KEY, None, "default_user_id")]
#[tokio::test]
async fn toolset_post_audit_identity(
    #[case] key: &str,
    #[case] header: Option<&str>,
    #[case] expected: &str,
) {
    let fixture = ToolsetFixture::new();
    let caller = context(key);
    let mut request = post(TOOLSET_URI, Some(&caller), MINIMAL_CREATE_BODY);
    if let Some(value) = header {
        request = with_changed_by(request, value);
    }
    let reply = call(fixture.router(), request).await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert_eq!(fixture.store().created()[0].touched_by, expected);
}

#[tokio::test]
async fn toolset_put_updates_toolset_200() {
    let fixture = ToolsetFixture::new();
    let reply = call(
        fixture.router(),
        put(TOOLSET_URI, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(reply.json::<MCPToolset>().toolset_id, "test-toolset-1");
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.update:test-toolset-1"),
            String::from("cache.invalidate:test-toolset-1")
        ]
    );
}

#[tokio::test]
async fn toolset_put_audit_identity() {
    let fixture = ToolsetFixture::new();
    let reply = call(
        fixture.router(),
        with_changed_by(
            put(TOOLSET_URI, Some(&context(HEADER_ADMIN_KEY)), UPDATE_BODY),
            "actor-x",
        ),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(fixture.store().updated()[0].touched_by, "actor-x");
}

#[tokio::test]
async fn toolset_put_patch_semantics() {
    let fixture = ToolsetFixture::new();
    let omitted = call(
        fixture.router(),
        put(
            TOOLSET_URI,
            Some(&admin()),
            r#"{"toolset_id":"test-toolset-1"}"#,
        ),
    )
    .await;
    assert_eq!(omitted.status(), StatusCode::OK);
    let cleared = call(
        fixture.router(),
        put(
            TOOLSET_URI,
            Some(&admin()),
            r#"{"toolset_id":"test-toolset-1","description":null}"#,
        ),
    )
    .await;
    assert_eq!(cleared.status(), StatusCode::OK);
    let calls = fixture.store().updated();
    assert_eq!(calls[0].data.toolset_name, Patch::Keep);
    assert_eq!(calls[0].data.description, Patch::Keep);
    assert_eq!(calls[0].data.tools, Patch::Keep);
    assert_eq!(
        calls[1].data.description,
        Patch::Clear,
        "an explicit null clears the description"
    );
}

#[tokio::test]
async fn toolset_put_patch_lists() {
    let fixture = ToolsetFixture::new();
    let emptied = call(
        fixture.router(),
        put(
            TOOLSET_URI,
            Some(&admin()),
            r#"{"toolset_id":"test-toolset-1","tools":[]}"#,
        ),
    )
    .await;
    assert_eq!(emptied.status(), StatusCode::OK);
    assert_eq!(
        fixture.store().updated()[0].data.tools,
        Patch::Set(Vec::new()),
        "an explicit empty list empties the tool selection"
    );
}

#[tokio::test]
async fn toolset_put_patch_names() {
    let fixture = ToolsetFixture::new();
    let unnamed = call(
        fixture.router(),
        put(
            TOOLSET_URI,
            Some(&admin()),
            r#"{"toolset_id":"test-toolset-1","toolset_name":null}"#,
        ),
    )
    .await;
    assert_eq!(unnamed.status(), StatusCode::OK);
    let renamed = call(
        fixture.router(),
        put(
            TOOLSET_URI,
            Some(&admin()),
            r#"{"toolset_id":"test-toolset-1","toolset_name":"renamed"}"#,
        ),
    )
    .await;
    assert_eq!(renamed.status(), StatusCode::OK);
    let calls = fixture.store().updated();
    assert_eq!(
        calls[0].data.toolset_name,
        Patch::Clear,
        "a null name is a no-op, never a clear"
    );
    assert_eq!(
        calls[1].data.toolset_name,
        Patch::Set(String::from("renamed"))
    );
}

#[tokio::test]
async fn toolset_delete_removes_toolset_202() {
    let fixture = ToolsetFixture::new();
    fixture
        .store()
        .seed(stored_toolset("test-toolset-1", "test-tools"));
    let reply = call(fixture.router(), delete(DETAIL_URI, Some(&admin()))).await;
    assert_eq!(reply.status(), StatusCode::ACCEPTED);
    assert!(reply.is_empty());
    assert_eq!(
        fixture.journal(),
        vec![
            String::from("store.delete:test-toolset-1"),
            String::from("cache.invalidate:test-toolset-1")
        ]
    );
    let again = call(fixture.router(), delete(DETAIL_URI, Some(&admin()))).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[rstest]
#[case::post_create("POST", TOOLSET_URI, MINIMAL_CREATE_BODY)]
#[case::get_list("GET", TOOLSET_URI, "")]
#[case::get_detail("GET", DETAIL_URI, "")]
#[case::put_update("PUT", TOOLSET_URI, UPDATE_BODY)]
#[case::delete_detail("DELETE", DETAIL_URI, "")]
#[tokio::test]
async fn toolset_database_missing_500(#[case] method: &str, #[case] uri: &str, #[case] body: &str) {
    let fixture = ToolsetFixture::new().without_database();
    let reply = call(fixture.router(), send(method, uri, Some(&admin()), body)).await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail()["error"], DATABASE_MESSAGE);
    assert!(fixture.store().created().is_empty());
    assert!(fixture.journal().is_empty());
}

#[tokio::test]
async fn toolset_database_check_precedes_admin_gate() {
    let fixture = ToolsetFixture::new().without_database();
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&viewer()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail()["error"], DATABASE_MESSAGE);
    assert!(fixture.store().created().is_empty());
    assert!(fixture.journal().is_empty());
}

fn assert_internal(reply: &Reply) {
    assert_eq!(reply.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let error = reply.error();
    assert_eq!(error.message, "Internal server error");
    assert_eq!(error.kind, "internal_server_error");
}

#[tokio::test]
async fn toolset_store_errors_500() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::Fails);
    let failed = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_internal(&failed);
    fixture.store().create_with(CreateBehavior::ToolsFails);
    let tools = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_internal(&tools);
}

#[tokio::test]
async fn toolset_store_errors_on_update_get_delete_500() {
    let fixture = ToolsetFixture::new();
    fixture.store().update_with(UpdateBehavior::Fails);
    let updated = call(
        fixture.router(),
        put(TOOLSET_URI, Some(&admin()), UPDATE_BODY),
    )
    .await;
    fixture.store().get_with(GetBehavior::Fails);
    let fetched = call(fixture.router(), get(DETAIL_URI, Some(&admin()))).await;
    fixture.store().delete_with(DeleteBehavior::Fails);
    let removed = call(fixture.router(), delete(DETAIL_URI, Some(&admin()))).await;
    assert_internal(&updated);
    assert_internal(&fetched);
    assert_internal(&removed);
}

fn assert_unavailable(reply: &Reply) {
    assert_eq!(reply.status(), StatusCode::SERVICE_UNAVAILABLE);
    let error = reply.error();
    assert_eq!(error.message, UNAVAILABLE_MESSAGE);
    assert_eq!(error.kind, "no_db_connection");
    assert_eq!(error.param.as_deref(), Some("None"));
    assert_eq!(error.code.as_deref(), Some("503"));
}

#[tokio::test]
async fn toolset_store_pool_failures_answer_503() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::Unavailable);
    let created = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_unavailable(&created);
    fixture.store().update_with(UpdateBehavior::Unavailable);
    let updated = call(
        fixture.router(),
        put(TOOLSET_URI, Some(&admin()), UPDATE_BODY),
    )
    .await;
    assert_unavailable(&updated);
}

#[tokio::test]
async fn toolset_store_connection_failures_answer_503() {
    let fixture = ToolsetFixture::new();
    fixture.store().get_with(GetBehavior::Unavailable);
    let fetched = call(fixture.router(), get(DETAIL_URI, Some(&admin()))).await;
    assert_unavailable(&fetched);
    fixture
        .store()
        .seed(stored_toolset("test-toolset-1", "test-tools"));
    fixture.store().delete_with(DeleteBehavior::Unavailable);
    let removed = call(fixture.router(), delete(DETAIL_URI, Some(&admin()))).await;
    assert_unavailable(&removed);
}

#[tokio::test]
async fn toolset_store_statement_timeout_answers_503() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::ServerError {
        code: "57014",
        message: "canceling statement due to statement timeout",
    });
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_unavailable(&reply);
}

#[tokio::test]
async fn toolset_store_lock_timeout_answers_503() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::ServerError {
        code: "55P03",
        message: "canceling statement due to lock timeout",
    });
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_unavailable(&reply);
}

#[tokio::test]
async fn toolset_store_cancelled_statement_stays_500() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::ServerError {
        code: "57014",
        message: "canceling statement due to user request",
    });
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_internal(&reply);
}

#[tokio::test]
async fn toolset_store_sqlstate_errors_stay_500() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::SqlState);
    let reply = call(
        fixture.router(),
        post(TOOLSET_URI, Some(&admin()), MINIMAL_CREATE_BODY),
    )
    .await;
    assert_internal(&reply);
}

#[tokio::test]
async fn toolset_body_validation_422() {
    let fixture = ToolsetFixture::new().without_database();
    let missing = call(fixture.router(), post(TOOLSET_URI, Some(&admin()), "{}")).await;
    assert_eq!(missing.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        missing.issues(),
        vec![TestIssue {
            kind: String::from("missing"),
            loc: vec![String::from("body"), String::from("toolset_name")],
            msg: String::from("Field required"),
        }]
    );
    let empty = call(fixture.router(), post(TOOLSET_URI, Some(&admin()), "")).await;
    assert_eq!(empty.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        empty.issues(),
        vec![TestIssue {
            kind: String::from("missing"),
            loc: vec![String::from("body")],
            msg: String::from("Field required"),
        }]
    );
    let unknown = call(
        fixture.router(),
        put(
            TOOLSET_URI,
            Some(&admin()),
            r#"{"toolset_id":"test-toolset-1","unexpected":true}"#,
        ),
    )
    .await;
    assert_eq!(unknown.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(fixture.journal().is_empty());
}
