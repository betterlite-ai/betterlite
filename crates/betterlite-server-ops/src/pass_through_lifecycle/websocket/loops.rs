use std::sync::Mutex;

use betterlite_core::api::realtime_contracts::close::CloseFrame;
use bytes::Bytes;
use futures_util::future::{Either, select};

use super::call::RelayView;
use super::session::{Session, note_client_text, note_server_frame};
use super::{ClientFrame, ClientSocket, SocketError, UpstreamEvent, UpstreamSocket};
use betterlite_server_passthrough::passthrough::websocket::rewrite_live_setup_model;

// the two sockets the relay pumps, with the session and the labels each direction reads
pub(super) struct Link<'link> {
    pub(super) client: &'link dyn ClientSocket,
    pub(super) upstream: &'link dyn UpstreamSocket,
    pub(super) session: &'link Mutex<Session>,
    pub(super) view: &'link RelayView<'link>,
}

// whichever socket woke first; only one turn is handled at a time
enum Turn {
    Client(Result<ClientFrame, SocketError>),
    Server(Result<UpstreamEvent, SocketError>),
}

// the client loop only ever ends cleanly, so its two endings carry no close
enum Flow {
    Continue,
    ClientFinished,
    UpstreamClosed(Option<CloseFrame>),
    UpstreamFailed(SocketError),
}

// asyncio.wait(FIRST_COMPLETED): the loop that finishes first decides, and the other one is dropped
pub(super) async fn pump(link: &Link<'_>) -> Result<Option<CloseFrame>, SocketError> {
    loop {
        let turn = match select(link.client.receive(), link.upstream.recv()).await {
            Either::Left((received, _upstream)) => Turn::Client(received),
            Either::Right((event, _client)) => Turn::Server(event),
        };
        match handle(link, turn).await {
            Flow::Continue => {}
            Flow::ClientFinished => return Ok(None),
            Flow::UpstreamClosed(close) => return Ok(close),
            Flow::UpstreamFailed(error) => return Err(error),
        }
    }
}

async fn handle(link: &Link<'_>, turn: Turn) -> Flow {
    match turn {
        Turn::Client(Ok(ClientFrame::Disconnect)) => client_finished(link).await,
        Turn::Client(Ok(ClientFrame::Text(text))) => forward_text(link, &text).await,
        Turn::Client(Ok(ClientFrame::Binary(bytes))) => forward_binary(link, &bytes).await,
        Turn::Client(Ok(ClientFrame::Other)) => Flow::Continue,
        Turn::Client(Err(error)) => forward_failed(link, &error).await,
        Turn::Server(Ok(UpstreamEvent::Text(text))) => relay_text(link, &text).await,
        Turn::Server(Ok(UpstreamEvent::Binary(bytes))) => relay_binary(link, &bytes).await,
        Turn::Server(Ok(UpstreamEvent::Closed(close))) => server_closed(close),
        Turn::Server(Err(error)) => upstream_failed(link, &error),
    }
}

async fn forward_text(link: &Link<'_>, text: &str) -> Flow {
    note_client_text(link.session, link.view, text);
    let rewriter = link
        .view
        .rewriter
        .map(|rewrite| -> &dyn Fn(&str) -> String { rewrite });
    let forwarded = rewrite_live_setup_model(text, rewriter);
    match link.upstream.send_text(&forwarded).await {
        Ok(()) => Flow::Continue,
        Err(error) => forward_failed(link, &error).await,
    }
}

async fn forward_binary(link: &Link<'_>, bytes: &Bytes) -> Flow {
    match link.upstream.send_bytes(bytes.clone()).await {
        Ok(()) => Flow::Continue,
        Err(error) => forward_failed(link, &error).await,
    }
}

async fn relay_text(link: &Link<'_>, text: &str) -> Flow {
    if let Err(error) = link.client.send_text(text).await {
        return upstream_failed(link, &error);
    }
    note_server_frame(link.session, link.view, text.as_bytes());
    Flow::Continue
}

async fn relay_binary(link: &Link<'_>, bytes: &Bytes) -> Flow {
    if let Err(error) = link.client.send_bytes(bytes.clone()).await {
        return upstream_failed(link, &error);
    }
    note_server_frame(link.session, link.view, bytes);
    Flow::Continue
}

// a client loop failure is logged and closed away, never raised: the session still logs its success row
async fn forward_failed(link: &Link<'_>, error: &SocketError) -> Flow {
    tracing::error!(
        "WebSocket passthrough ({}): error forwarding client message: {error}",
        link.view.endpoint
    );
    client_finished(link).await
}

async fn client_finished(link: &Link<'_>) -> Flow {
    drop(link.upstream.close().await);
    Flow::ClientFinished
}

fn server_closed(close: Option<CloseFrame>) -> Flow {
    let described = close.as_ref().map_or_else(
        || "no close frame".to_owned(),
        |frame| format!("code {} reason {}", frame.code, frame.reason),
    );
    tracing::debug!("Upstream WebSocket connection closed: {described}");
    Flow::UpstreamClosed(close)
}

fn upstream_failed(link: &Link<'_>, error: &SocketError) -> Flow {
    tracing::debug!("Exception in forward_upstream_to_client: {error}");
    tracing::error!(
        "WebSocket passthrough ({}): error forwarding upstream message: {error}",
        link.view.endpoint
    );
    Flow::UpstreamFailed(error.clone())
}
