#![cfg(test)]

mod grants;
mod harness;
mod persistence;
mod postgres;
mod request;
mod support;

#[tokio::test]
async fn postgres_pinned_rows() {
    let checked = postgres::pinned_rows().await;
    assert_eq!(checked, 6, "the stored representation is pinned");
}

#[tokio::test]
async fn postgres_failure_effects() {
    let checked = postgres::failure_effects().await;
    assert_eq!(checked, 3, "the guarded write and its failures are pinned");
}
