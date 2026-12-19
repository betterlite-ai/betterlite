use betterlite_core::api::realtime_backend_transport::error::{
    ClientCloseError, is_ignorable_close,
};
use betterlite_core::api::realtime_backend_transport::protocol::{ClientHandle, ClientSlot};
use betterlite_core::api::realtime_contracts::close::{
    close_after_handshake_refusal, realtime_error_event,
};
use betterlite_openai::realtime::failure::{
    ClientAction, RealtimeClose, RealtimeFailure, client_action,
};
use betterlite_redact::secret::Redactor;

use super::error::RealtimeSessionError;
use super::plan::FailureShape;

// What the direct handler does once a failure escapes: the OpenAI and xAI close with no event, Azure notices then closes and swallows
pub(super) async fn handle(
    shape: FailureShape,
    error: &RealtimeSessionError,
    client: &ClientHandle,
    redactor: &Redactor,
) -> Result<(), RealtimeSessionError> {
    match shape {
        FailureShape::OpenAi => openai(error, client, redactor).await,
        FailureShape::Azure => azure(error, client).await,
    }
}

// B528's client_action with no event sent first: the redacted 1011 close, and the close failure the handler decides on
async fn openai(
    error: &RealtimeSessionError,
    client: &ClientHandle,
    redactor: &Redactor,
) -> Result<(), RealtimeSessionError> {
    let message = error.to_string();
    match client_action(RealtimeFailure::Other { message: &message }, redactor)? {
        ClientAction::Close(close) => close_client(client, &close).await,
        ClientAction::RefuseHandshake { status_code } => {
            let mut slot = ClientSlot {
                handle: client.clone(),
            };
            close_after_handshake_refusal(&mut slot, status_code)
                .await
                .map_err(RealtimeSessionError::Contract)
        }
        // an action that already swallowed its close failure has nothing left to do
        ClientAction::IgnoreCloseFailure { attempted } => {
            drop(close_client(client, &attempted).await);
            Ok(())
        }
    }
}

// Only a RuntimeError naming the completed or closing socket is ignored; any other close failure keeps its own class
async fn close_client(
    client: &ClientHandle,
    close: &RealtimeClose,
) -> Result<(), RealtimeSessionError> {
    match client
        .socket
        .lock()
        .await
        .close(close.code, Some(&close.reason))
        .await
    {
        Ok(()) => Ok(()),
        Err(close_error @ ClientCloseError::Runtime { .. }) if is_ignorable_close(&close_error) => {
            Ok(())
        }
        Err(close_error @ ClientCloseError::Runtime { .. }) => {
            Err(RealtimeSessionError::UnexpectedClose { close_error })
        }
        Err(close_error) => Err(RealtimeSessionError::Close(close_error)),
    }
}

// AzureOpenAIRealtime's generic except: one server_error notice, then the 1011 close, each failure swallowed
async fn azure(
    error: &RealtimeSessionError,
    client: &ClientHandle,
) -> Result<(), RealtimeSessionError> {
    tracing::error!("Error in AzureOpenAIRealtime.async_realtime: {error}");
    let event = realtime_error_event("Internal server error", "server_error")?;
    if let Err(send_error) = client.socket.lock().await.send_text(&event).await {
        tracing::debug!("Could not send the realtime error event to the client: {send_error}");
    }
    if let Err(close_error) = client
        .socket
        .lock()
        .await
        .close(1011, Some("Internal server error"))
        .await
    {
        tracing::debug!("Could not close the realtime client: {close_error}");
    }
    Ok(())
}
