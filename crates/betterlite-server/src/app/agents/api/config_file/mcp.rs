use std::future::Future;
use std::io::{self, ErrorKind};
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use betterlite_server_mcp::proxy_config_state::error::ConfigStateError;
use futures_util::future::{Either, select};
use opentelemetry::{Context, context::FutureExt as _};
use tokio::sync::Notify;
use tokio::task::JoinError;
use tokio_util::task::TaskTracker;

use super::{LOCK_WAIT, LockedConfig};

// ConfigStore has no request argument. Pass the handoff through the handler's async context.
#[derive(Default)]
struct FileHandoff {
    locked: Notify,
    tracked: Notify,
}

pub(crate) async fn track_publication(
    State(tracker): State<TaskTracker>,
    request: Request,
    next: Next,
) -> Response {
    // Only the MCP publication reaches open_for_edit, and its other methods answer 405 before the handler.
    if request.uri().path() != "/v1/mcp/make_public" {
        return next.run(request).await;
    }
    track_edit(&tracker, next.run(request))
        .await
        .unwrap_or_else(|error| {
            tracing::error!(%error, "MCP file publication stopped");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        })
}

pub(crate) async fn track_edit<F>(tracker: &TaskTracker, handler: F) -> Result<F::Output, JoinError>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    let signal = Arc::new(FileHandoff::default());
    let context = Context::current_with_value(Arc::clone(&signal));
    let request = Box::pin(handler.with_context(context));
    // Keep the entire remaining handler, so its writer permit covers the registry update too.
    match select(request, Box::pin(signal.locked.notified())).await {
        Either::Left((response, _waiting)) => Ok(response),
        Either::Right(((), publication)) => {
            let task = tracker.spawn(publication);
            signal.tracked.notify_one();
            task.await
        }
    }
}

pub(crate) async fn open_for_edit(path: PathBuf) -> Result<LockedConfig, ConfigStateError> {
    let file = LockedConfig::open(path, LOCK_WAIT).await?;
    let context = Context::current();
    let signal =
        context
            .get::<Arc<FileHandoff>>()
            .ok_or_else(|| ConfigStateError::WriteConfigFile {
                path: file.path.clone(),
                source: io::Error::from(ErrorKind::NotConnected),
            })?;
    signal.locked.notify_one();
    signal.tracked.notified().await;
    Ok(file)
}
