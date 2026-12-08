use super::support::{Environment, FakeBackend, admin, cipher, principal, request};

// The source counts teams and refuses beyond the paid license's cap; betterlite has no cap (docs/deviations/B804.yaml).
#[tokio::test]
async fn native_team_creation_has_no_license_cap() {
    let environment = Environment::new(FakeBackend::with_database());
    for index in 0..6 {
        let body = format!(r#"{{"team_alias":"team-{index}"}}"#);
        let team = request(&body);
        environment
            .run(&team, &admin(), &principal(true), &cipher())
            .await
            .expect("no team-count license cap");
    }
}
