#![cfg(test)]

mod contract;
mod postgres;
mod support;

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    postgres::failure_effects().await;
}
