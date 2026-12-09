use axum::body::Bytes;
use axum::extract::{Extension, Request};
use axum::http::request::Parts;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use tokio_util::task::TaskTracker;

use crate::api::anthropic_messages_routes::errors::answer::missing_key_response;
use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::pre_call::rewrites::resolve_call_id;

pub(super) struct Incoming {
    pub(super) parts: Parts,
    pub(super) bytes: Bytes,
    pub(super) call_id: String,
    pub(super) auth: UserAPIKeyAuth,
    pub(super) tasks: TaskTracker,
}

pub(super) async fn read(
    caller: Option<Extension<AuthContext>>,
    tasks: Extension<TaskTracker>,
    request: Request,
    limit: usize,
) -> Result<Incoming, Box<Response>> {
    let Some(auth) =
        caller.and_then(|Extension(context)| context.principal.source_key.0.as_ref().cloned())
    else {
        return Err(Box::new(missing_key_response()));
    };
    let (parts, body) = request.into_parts();
    let call_id = resolve_call_id(
        parts
            .headers
            .get("x-litellm-call-id")
            .and_then(|value| value.to_str().ok()),
    );
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => {
            return Err(Box::new(body_too_large_response(observed, limit)));
        }
        Err(BufferError::Unreadable(_reason)) => {
            return Err(Box::new(unreadable_body_response()));
        }
    };
    Ok(Incoming {
        parts,
        bytes,
        call_id,
        auth,
        tasks: tasks.0,
    })
}
