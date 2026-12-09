#![cfg(test)]
mod fixture;
use self::fixture::{clients, request, server};
use super::{ClientFactory as _, Connection as _};
use betterlite_core::api::mcp_client_resources::types::GetPromptRequestParams;
use betterlite_db::mcp_stored_contracts::MCPTransport;
use betterlite_mcp::request_context::McpContext;
use rstest::rstest;
use url::Url;

enum Operation {
    Prompts,
    Resources,
    Templates,
    Details,
}
#[rstest]
#[case::prompts(Operation::Prompts)]
#[case::resources(Operation::Resources)]
#[case::templates(Operation::Templates)]
#[case::details(Operation::Details)]
#[tokio::test]
async fn live_calls_raise_errors(#[case] operation: Operation) {
    let mut server = server();
    server.fields.url = Some("not a url".to_owned());
    let clients = clients();
    let mut client = clients
        .create(&mut request(&server), &mut McpContext::default())
        .await
        .unwrap();
    assert_eq!(
        client.fingerprint().unwrap(),
        "01622e63e166de2609c27fa348949cc51776c58028612bf324aa39e34c0be0f8"
    );
    match operation {
        Operation::Prompts => {
            client.list_prompts().await.unwrap_err();
        }
        Operation::Resources => {
            client.list_resources().await.unwrap_err();
        }
        Operation::Templates => {
            client.list_templates().await.unwrap_err();
        }
        Operation::Details => {
            client
                .get_prompt(GetPromptRequestParams::default())
                .await
                .unwrap_err();
            client
                .read_resource(Url::parse("file:///r").unwrap())
                .await
                .unwrap_err();
        }
    }
    clients.tasks.close();
    clients.tasks.wait().await;
}

use super::local_call;
use crate::mcp::upstream_discovery::DiscoveryError;
use futures_util::{FutureExt as _, poll};
use std::future::pending;
use std::{fs, sync::Arc};
use tempfile::NamedTempFile;
use tokio::sync::oneshot;
use tokio_util::task::LocalPoolHandle;
use tracing::instrument::WithSubscriber as _;

#[tokio::test]
async fn local_results_propagate() {
    let pool = LocalPoolHandle::new(1);
    let log = NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(log.reopen().unwrap()))
        .with_ansi(false)
        .finish();
    assert_eq!(
        local_call(&pool, || async {
            tracing::info!("local listing completed");
            Ok(7_u8)
        }
        .boxed_local())
        .with_subscriber(subscriber)
        .await
        .unwrap(),
        7
    );
    assert!(
        fs::read_to_string(log.path())
            .unwrap()
            .contains("local listing completed")
    );
    let error = local_call(&pool, || {
        async { Err::<(), _>(DiscoveryError::InvalidEntry) }.boxed_local()
    })
    .await
    .unwrap_err();
    assert!(matches!(error, DiscoveryError::InvalidEntry));
}

#[tokio::test]
async fn local_call_cancels_on_drop() {
    let pool = LocalPoolHandle::new(1);
    let (started, ready) = oneshot::channel();
    let (finished, closed) = oneshot::channel::<()>();
    let mut call = Box::pin(local_call(&pool, move || {
        async move {
            let _finished = finished;
            started.send(()).unwrap();
            pending::<Result<(), DiscoveryError>>().await
        }
        .boxed_local()
    }));
    assert!(poll!(&mut call).is_pending());
    ready.await.unwrap();
    drop(call);
    closed.await.unwrap_err();
}

#[tokio::test]
async fn local_task_failure_propagates() {
    let pool = LocalPoolHandle::new(1);
    let error = local_call::<_, _, ()>(&pool, || async { panic!("fixture task failure") })
        .await
        .unwrap_err();
    assert!(matches!(error, DiscoveryError::LocalTask(_)));
}
#[test]
fn live_stdio_gate() {
    let mut server = server();
    let clients = clients();
    assert!(!clients.skip_blocked_stdio(&server, "prompt"));
    server.fields.transport = MCPTransport::Stdio;
    assert!(clients.skip_blocked_stdio(&server, "resource"));
}
