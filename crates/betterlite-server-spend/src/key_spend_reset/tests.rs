#![cfg(test)]

mod behavior;
mod postgres_support;
mod support;

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres_support::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres_support::failure_effects().await;
}
