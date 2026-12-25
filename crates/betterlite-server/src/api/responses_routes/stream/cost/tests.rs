#![cfg(test)]

use super::ZeroCounts;
use betterlite_core::cost::prepare::BillingTokenCounter as _;

// A priced terminal carries its token counts, so the counter must never invent any.
#[tokio::test]
async fn a_priced_terminal_never_counts_tokens() {
    let counter = ZeroCounts;
    assert_eq!(counter.count_messages("gpt-4o", &[]).await.unwrap(), 0);
    assert_eq!(counter.count_text("gpt-4o", "hello").await.unwrap(), 0);
}
