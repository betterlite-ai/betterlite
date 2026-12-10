#![cfg(test)]

mod audit;
mod invalidation;
mod native;
mod postgres;
mod postgres_failures;
mod postgres_more;
mod preflight;
mod support;

// the task's postgres-tests check selects these two paths at team_create::tests::<name>
#[tokio::test]
async fn postgres_pinned_rows() {
    Box::pin(postgres::pinned_rows()).await;
}

#[tokio::test]
async fn postgres_failure_effects() {
    Box::pin(postgres_failures::failure_effects()).await;
}
