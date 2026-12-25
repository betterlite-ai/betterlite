#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_logging::otel::legacy_policy::span_time::SpanTime;
use chrono::{DateTime, FixedOffset, Utc};

use super::support::{
    CreateBehavior, FakeClock, RecordingSpanHooks, SessionFixture, ToolsetFixture, admin, call,
    get, post, with_parent_span,
};
use betterlite_server_management::management_effects::fixtures::harness::parent_span;

const TOOLSET_URI: &str = "/v1/mcp/toolset";
const SESSIONS_URI: &str = "/v1/mcp/sessions";
const CREATE_BODY: &str = r#"{"toolset_name":"test-tools"}"#;

fn span_entries(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| entry.starts_with("span."))
        .cloned()
        .collect()
}

#[tokio::test]
async fn success_span_reaches_the_configured_hooks() {
    let fixture = ToolsetFixture::new();
    let hooks = RecordingSpanHooks::new(fixture.journal_handle());
    let toolset = fixture.with_span_hooks(hooks);
    let request = with_parent_span(
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
        parent_span(),
    );
    let reply = call(toolset.router(), request).await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert_eq!(
        span_entries(&toolset.journal()),
        vec![String::from(
            "span.success:add_mcp_toolset:exception=false:parent=true"
        )]
    );
}

#[tokio::test]
async fn failure_span_reaches_the_configured_hooks() {
    let fixture = ToolsetFixture::new();
    fixture.store().create_with(CreateBehavior::Duplicate);
    let hooks = RecordingSpanHooks::new(fixture.journal_handle());
    let toolset = fixture.with_span_hooks(hooks);
    let request = with_parent_span(
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
        parent_span(),
    );
    let reply = call(toolset.router(), request).await;
    assert_eq!(reply.status(), StatusCode::CONFLICT);
    assert_eq!(
        span_entries(&toolset.journal()),
        vec![String::from(
            "span.failure:add_mcp_toolset:exception=true:parent=true"
        )]
    );
}

#[tokio::test]
async fn no_parent_span_sends_no_management_span() {
    let fixture = ToolsetFixture::new();
    let hooks = RecordingSpanHooks::new(fixture.journal_handle());
    let toolset = fixture.with_span_hooks(hooks);
    let reply = call(
        toolset.router(),
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
    )
    .await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert!(span_entries(&toolset.journal()).is_empty());
}

#[tokio::test]
async fn otel_v2_skips_the_management_span() {
    let fixture = ToolsetFixture::new();
    let hooks = RecordingSpanHooks::new(fixture.journal_handle());
    let toolset = fixture.with_span_hooks(hooks).with_otel_v2(true);
    let request = with_parent_span(
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
        parent_span(),
    );
    let reply = call(toolset.router(), request).await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    assert!(span_entries(&toolset.journal()).is_empty());
}

#[tokio::test]
async fn the_management_span_uses_the_injected_clock() {
    let at = "2001-02-03T04:05:06Z"
        .parse::<DateTime<FixedOffset>>()
        .unwrap();
    let fixture = ToolsetFixture::new();
    let hooks = RecordingSpanHooks::new(fixture.journal_handle());
    let recording = Arc::clone(&hooks);
    let clock = Arc::new(FakeClock(at));
    let toolset = fixture.with_span_hooks(recording).with_clock(clock);
    let request = with_parent_span(
        post(TOOLSET_URI, Some(&admin()), CREATE_BODY),
        parent_span(),
    );
    let reply = call(toolset.router(), request).await;
    assert_eq!(reply.status(), StatusCode::CREATED);
    let expected = SpanTime::DateTime(at.with_timezone(&Utc));
    assert_eq!(hooks.times(), vec![(expected, expected)]);
}

#[tokio::test]
async fn session_success_span_reaches_the_configured_hooks() {
    let fixture = SessionFixture::new();
    let hooks = RecordingSpanHooks::new(fixture.journal_handle());
    let sessions = fixture.with_span_hooks(hooks);
    let request = with_parent_span(get(SESSIONS_URI, Some(&admin())), parent_span());
    let reply = call(sessions.router(), request).await;
    assert_eq!(reply.status(), StatusCode::OK);
    assert_eq!(
        span_entries(&sessions.journal()),
        vec![String::from(
            "span.success:get_mcp_gateway_sessions:exception=false:parent=true"
        )]
    );
}
