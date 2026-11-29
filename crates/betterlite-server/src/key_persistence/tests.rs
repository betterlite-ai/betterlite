#![cfg(test)]
#![cfg_attr(
    test,
    expect(
        clippy::too_many_lines,
        reason = "each key persistence scenario seeds whole rows and asserts a full payload"
    )
)]

mod behavior;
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
