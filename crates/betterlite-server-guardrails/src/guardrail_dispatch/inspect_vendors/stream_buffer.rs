use betterlite_guardrails::guardrail_message_scope::StreamItem;
use tokio::sync::mpsc::{Receiver, Sender};

pub(super) async fn drain(input: &mut Receiver<StreamItem>) -> Vec<StreamItem> {
    let mut items = Vec::new();
    while let Some(item) = input.recv().await {
        items.push(item);
    }
    items
}
pub(super) async fn forward(output: &Sender<StreamItem>, items: Vec<StreamItem>) {
    for item in items {
        let delivered = output.send(item).await;
        if delivered.is_err() {
            break;
        }
    }
}
pub(super) async fn relay(input: &mut Receiver<StreamItem>, output: &Sender<StreamItem>) {
    while let Some(item) = input.recv().await {
        if output.send(item).await.is_err() {
            return;
        }
    }
}
