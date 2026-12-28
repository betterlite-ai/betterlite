#![cfg(test)]
#![cfg_attr(
    test,
    expect(
        clippy::cognitive_complexity,
        clippy::shadow_unrelated,
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "each key persistence scenario seeds whole rows, asserts a full payload check by check, and rebinds the prepared key, state and row as it moves to the next case; the fixture helper threads the state parts it builds"
    )
)]

mod behavior;
mod postgres;
mod rotation;
mod support;
mod writes;

#[tokio::test]
async fn postgres_pinned_rows() {
    postgres::pinned_rows().await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    Box::pin(postgres::failure_effects()).await;
}
