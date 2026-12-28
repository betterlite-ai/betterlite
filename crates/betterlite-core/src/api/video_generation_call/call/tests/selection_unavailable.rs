use super::support::{Bench, Outcome, handled, lookups, request};

#[test]
fn generation_selects_the_eden_config_for_a_seller_model() {
    let mut bench = Bench::new(Outcome::Answers);
    let mut call = request();
    call.custom_llm_provider = Some("edenai".to_owned());
    call.model = Some("pruna/p-video".to_owned());
    bench.run(call).expect("the installed config answers");
    assert_eq!(lookups(&bench.journal), ["EdenAIVideoConfig"]);
    let seen = handled(&bench.journal);
    assert_eq!(seen.model, "pruna/p-video");
    assert_eq!(seen.custom_llm_provider, "edenai");
}
