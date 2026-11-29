#![cfg(test)]
#![cfg_attr(
    test,
    expect(
        clippy::shadow_unrelated,
        clippy::too_many_lines,
        reason = "each key persistence scenario seeds whole rows, asserts a full payload, and rebinds the prepared key, state and row as it moves to the next case"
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
