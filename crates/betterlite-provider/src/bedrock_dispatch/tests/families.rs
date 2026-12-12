#![cfg(test)]

use super::{Globals, Tag, call, catalog, compose};
use rstest::rstest;

#[rstest]
#[case::titan("amazon.titan", Tag::Titan)]
#[case::meta("meta.foo", Tag::Llama)]
#[case::llama("llama.foo", Tag::Llama)]
#[case::ai21("ai21.foo", Tag::Ai21)]
#[case::cohere("cohere.foo", Tag::Cohere)]
#[case::mistral("mistral.foo", Tag::Mistral)]
#[case::nova("amazon.nova", Tag::Nova)]
#[case::qwen3("qwen3.foo", Tag::Qwen3)]
#[case::qwen2("qwen2.foo", Tag::Qwen2)]
#[case::twelvelabs("twelvelabs.foo", Tag::TwelveLabs)]
#[case::mantle("mantle/foo", Tag::Mantle)]
#[case::converse_like("converse_like/foo", Tag::Converse)]
fn family_tag(#[case] model: &str, #[case] expected: Tag) {
    let answer = compose(call(model), &Globals::default(), &catalog()).unwrap();
    assert_eq!(answer.tag, expected);
}

#[rstest]
#[case::moonshot("moonshot.foo")]
#[case::deepseek("deepseek_r1.foo")]
fn unavailable_invoke(#[case] model: &str) {
    let error = compose(call(model), &Globals::default(), &catalog()).unwrap_err();
    assert_eq!(
        error.to_string(),
        "no Bedrock invoke config is installed for 'moonshot'"
    );
}
