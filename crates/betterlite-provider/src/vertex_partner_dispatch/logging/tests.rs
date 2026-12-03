use super::PartnerLogging;

#[test]
fn environment_uses_the_partner_clock() {
    let logging = PartnerLogging::new("partner-model").expect("logging state is built");
    let environment = logging
        .environment()
        .expect("the call environment is built");
    assert_eq!(environment.now.to_rfc3339(), "2026-01-01T00:00:05+00:00");
}
