use super::support::{Environment, FakeBackend, admin, cipher, principal, request};

// The source counts teams and refuses beyond the paid license's cap; betterlite has no cap (docs/deviations/B804.yaml).
#[tokio::test]
async fn native_team_creation_has_no_license_cap() {
    let environment = Environment::new(FakeBackend::default().with_database());
    Box::pin(created(&environment, "team-0")).await;
    Box::pin(created(&environment, "team-1")).await;
    Box::pin(created(&environment, "team-2")).await;
    Box::pin(created(&environment, "team-3")).await;
    Box::pin(created(&environment, "team-4")).await;
    Box::pin(created(&environment, "team-5")).await;
}

async fn created(environment: &Environment, alias: &str) {
    let body = format!(r#"{{"team_alias":"{alias}"}}"#);
    let team = request(&body);
    environment
        .run(&team, &admin(), &principal(true), &cipher())
        .await
        .expect("no team-count license cap");
}
