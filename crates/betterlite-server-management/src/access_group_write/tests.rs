#![cfg(test)]

mod error;
mod http;
mod pipeline;
mod postgres;
mod postgres_support;
mod support;

// The two checks anchor on these top-level names, so the bodies stay here and the work lives beside them
#[tokio::test]
async fn postgres_pinned_rows() {
    let database = postgres_support::TestDatabase::start().await;
    postgres::pinned_rows(&database).await;
    database.close().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    let database = postgres_support::TestDatabase::start().await;
    postgres::failure_effects(&database).await;
    database.close().await;
}
