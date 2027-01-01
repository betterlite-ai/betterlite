#![cfg(test)]

mod cases;
mod fixture;
mod identity;
mod secrets;
mod support;

#[rstest::rstest]
#[case::current(r#"".""#)]
#[case::parent(r#""..""#)]
fn refuses_dot_model_id(#[case] value: &'static str) {
    let mut probe = fixture::fixture_probe();
    probe.optional_params.push(("model_id", value));
    let outcome = fixture::run(&probe);
    assert_eq!(outcome.error().status(), Some(400));
    assert!(outcome.factory_requests.is_empty());
}
