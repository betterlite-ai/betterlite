use std::sync::Mutex;

use betterlite_core::api::realtime_contracts::close::CloseFrame;
use bytes::Bytes;
use tokio::select;

use super::call::{RelayCall, RelayView};
use super::session::{Session, note_client_text, note_server_frame};
use super::{ClientFrame, ClientSocket, SocketError, UpstreamEvent, UpstreamSocket};
use crate::passthrough::websocket::rewrite_live_setup_model;

// the client loop only ever ends cleanly, so its two endings carry no close
enum Flow {
    Continue,
    ClientFinished,
    UpstreamClosed(Option<CloseFrame>),
    UpstreamFailed(SocketError),
}

// asyncio.wait(FIRST_COMPLETED): the loop that finishes first decides, and the other one is dropped
pub(super) async fn pump(
    call: &RelayCall<'_>,
    upstream: &dyn UpstreamSocket,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
) -> Result<Option<CloseFrame>, SocketError> {
    loop {
        let flow = select! {
            biased;
            received = call.client.receive() => {
                client_turn(upstream, session, view, received).await
            },
            event = upstream.recv() => upstream_turn(call.client, session, view, event).await,
        };
        match flow {
            Flow::Continue => {}
            Flow::ClientFinished => return Ok(None),
            Flow::UpstreamClosed(close) => return Ok(close),
            Flow::UpstreamFailed(error) => return Err(error),
        }
    }
}

async fn client_turn(
    upstream: &dyn UpstreamSocket,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
    received: Result<ClientFrame, SocketError>,
) -> Flow {
    let frame = match received {
        Ok(frame) => frame,
        Err(error) => return forward_failed(upstream, view, &error).await,
    };
    match frame {
        ClientFrame::Disconnect => {
            drop(upstream.close().await);
            Flow::ClientFinished
        }
        ClientFrame::Text(text) => forward_text(upstream, session, view, &text).await,
        ClientFrame::Binary(bytes) => forward_binary(upstream, view, &bytes).await,
        ClientFrame::Other => Flow::Continue,
    }
}

async fn forward_text(
    upstream: &dyn UpstreamSocket,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
    text: &str,
) -> Flow {
    note_client_text(session, view, text);
    let forwarded = rewrite_live_setup_model(text, view.rewriter);
    match upstream.send_text(&forwarded).await {
        Ok(()) => Flow::Continue,
        Err(error) => forward_failed(upstream, view, &error).await,
    }
}

async fn forward_binary(
    upstream: &dyn UpstreamSocket,
    view: &RelayView<'_>,
    bytes: &Bytes,
) -> Flow {
    match upstream.send_bytes(bytes.clone()).await {
        Ok(()) => Flow::Continue,
        Err(error) => forward_failed(upstream, view, &error).await,
    }
}

// a client loop failure is logged and closed away, never raised: the session still logs its success row
async fn forward_failed(
    upstream: &dyn UpstreamSocket,
    view: &RelayView<'_>,
    error: &SocketError,
) -> Flow {
    tracing::error!(
        "WebSocket passthrough ({}): error forwarding client message: {error}",
        view.endpoint
    );
    drop(upstream.close().await);
    Flow::ClientFinished
}

async fn upstream_turn(
    client: &dyn ClientSocket,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
    event: Result<UpstreamEvent, SocketError>,
) -> Flow {
    match event {
        Err(error) => upstream_failed(view, &error),
        Ok(UpstreamEvent::Closed(close)) => {
            let described = close.as_ref().map_or_else(
                || "no close frame".to_owned(),
                |frame| format!("code {} reason {}", frame.code, frame.reason),
            );
            tracing::debug!("Upstream WebSocket connection closed: {described}");
            Flow::UpstreamClosed(close)
        }
        Ok(UpstreamEvent::Text(text)) => relay_text(client, session, view, &text).await,
        Ok(UpstreamEvent::Binary(bytes)) => relay_binary(client, session, view, &bytes).await,
    }
}

async fn relay_text(
    client: &dyn ClientSocket,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
    text: &str,
) -> Flow {
    if let Err(error) = client.send_text(text).await {
        return upstream_failed(view, &error);
    }
    note_server_frame(session, view, text.as_bytes());
    Flow::Continue
}

async fn relay_binary(
    client: &dyn ClientSocket,
    session: &Mutex<Session>,
    view: &RelayView<'_>,
    bytes: &Bytes,
) -> Flow {
    if let Err(error) = client.send_bytes(bytes.clone()).await {
        return upstream_failed(view, &error);
    }
    note_server_frame(session, view, bytes);
    Flow::Continue
}

fn upstream_failed(view: &RelayView<'_>, error: &SocketError) -> Flow {
    tracing::debug!("Exception in forward_upstream_to_client: {error}");
    tracing::error!(
        "WebSocket passthrough ({}): error forwarding upstream message: {error}",
        view.endpoint
    );
    Flow::UpstreamFailed(error.clone())
}
