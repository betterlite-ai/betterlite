#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_errors::ports::FailureHookCall;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_error::proxy_error_types::ProxyErrorTypes;
use betterlite_models::model_registration::JsonObject;
use rstest::rstest;

use super::{ProxyAuthFailureHook, raised};
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::proxy_logging::testing::proxy_logging;
use crate::state::auth_errors::AuthFailureHook as _;

const REFUSED: &str = "bad key";

fn refused(detail: &str, status_code: u16) -> AuthFailure {
    AuthFailure::Http {
        detail: detail.to_owned(),
        param: None,
        status_code,
        invalid_virtual_key: false,
    }
}

// the callback's HTTPException becomes the rejection, and no answer keeps the one auth raised
#[rstest]
#[case::kept(None, None)]
#[case::replaced(
    Some(HttpException { status: 403, detail: "go away".to_owned() }),
    Some(refused("go away", 403))
)]
#[tokio::test]
async fn a_callback_exception_replaces_the_rejection(
    #[case] answer: Option<HttpException>,
    #[case] expected: Option<AuthFailure>,
) {
    let test = proxy_logging().unwrap();
    test.hooks.set_failure(answer);
    let hook = ProxyAuthFailureHook {
        logging: Arc::clone(&test.logging),
    };
    let identity = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    let data = JsonObject::new();
    let original = refused(REFUSED, 401);
    let call = FailureHookCall {
        request_data: &data,
        original: &original,
        identity: &identity,
        error_type: ProxyErrorTypes::AuthError,
        route: "/v1/chat/completions",
    };
    assert_eq!(hook.transform(call).await.unwrap(), expected);
    assert_eq!(test.hooks.calls().failures, 1);
}

#[rstest]
#[case::http(
    refused(REFUSED, 401),
    ProxyHookError::Http { status: 401, detail: REFUSED.to_owned() }
)]
#[case::other(
    AuthFailure::Other { message: "no db".to_owned(), param: None },
    ProxyHookError::Other("no db".to_owned())
)]
#[test]
fn the_callbacks_get_the_exception_auth_raised(
    #[case] failure: AuthFailure,
    #[case] expected: ProxyHookError,
) {
    assert_eq!(raised(&failure), expected);
}
