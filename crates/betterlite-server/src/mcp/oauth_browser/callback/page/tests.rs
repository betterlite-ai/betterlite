#![cfg(test)]

use axum::http::StatusCode;
use betterlite_mcp::oauth_state::state_cookie::{ClearCookie, SameSite};

use super::{INCOMPLETE_BODY, error_page, missing_parameters_page, oauth_error_page};
use crate::mcp::oauth_browser::callback::{CallbackParams, CallbackReply};

fn params(code: Option<&str>, state: Option<&str>) -> CallbackParams {
    CallbackParams {
        code: code.map(str::to_owned),
        state: state.map(str::to_owned),
        error: None,
        error_description: None,
        error_uri: None,
    }
}

#[test]
fn the_missing_parameters_page_names_each_missing_parameter() {
    let CallbackReply::Page {
        status,
        body,
        clear,
    } = missing_parameters_page(&params(None, None))
    else {
        panic!("a missing parameter renders a page");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(clear, None);
    assert_eq!(
        body,
        "<html><body><h2>Authentication failed</h2><p><strong>Error:</strong> invalid_request</p><p>Missing authorization &#x27;code&#x27; and &#x27;state&#x27; parameter(s).</p><p>You can close this window and try again.</p></body></html>"
    );
}

#[test]
fn the_missing_parameters_page_names_only_the_absent_field() {
    let CallbackReply::Page { body, .. } = missing_parameters_page(&params(Some("c"), None)) else {
        panic!("a missing parameter renders a page");
    };
    assert!(body.contains("<p>Missing authorization &#x27;state&#x27; parameter(s).</p>"));
}

#[test]
fn an_error_page_escapes_the_error_and_the_description() {
    assert_eq!(
        oauth_error_page("<bad>", Some("a & b")),
        "<html><body><h2>Authentication failed</h2><p><strong>Error:</strong> &lt;bad&gt;</p><p>a &amp; b</p><p>You can close this window and try again.</p></body></html>"
    );
}

#[test]
fn an_empty_error_and_description_are_omitted() {
    assert_eq!(
        oauth_error_page("", Some("")),
        "<html><body><h2>Authentication failed</h2><p><strong>Error:</strong> unknown_error</p><p>You can close this window and try again.</p></body></html>"
    );
}

#[test]
fn an_error_page_carries_its_status_and_cookie_clear() {
    let clear = ClearCookie {
        name: "mcp_oauth_state_s1".to_owned(),
        path: "/".to_owned(),
        secure: false,
        http_only: true,
        same_site: SameSite::Lax,
    };
    let CallbackReply::Page {
        status,
        clear: cleared,
        ..
    } = error_page("invalid_request", Some("why"), Some(clear.clone()))
    else {
        panic!("an IdP error without a usable state renders a page");
    };
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(cleared, Some(clear));
}

#[test]
fn the_incomplete_page_is_the_litellm_text() {
    assert_eq!(
        INCOMPLETE_BODY,
        "<html><body>Authentication incomplete. You can close this window.</body></html>"
    );
}
