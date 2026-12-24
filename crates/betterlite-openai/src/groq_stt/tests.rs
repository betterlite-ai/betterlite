#![cfg(test)]

use betterlite_context::non_default_params::Params;
use betterlite_context::non_default_params::mapper::OptionalParamsMapper as _;
use rstest::rstest;
use serde_json::{Map, Value};

use super::{
    GroqSttMapper, MapParams, SUPPORTED_PARAMS, SUPPORTED_RESPONSE_FORMATS, map_openai_params_stt,
};

fn object(text: &str) -> Map<String, Value> {
    serde_json::from_str(text).expect("a JSON object")
}

#[derive(Clone, Copy, Debug)]
enum DropMode {
    None,
    Call,
    Global,
}

fn mapped(non_default: &str, optional: &str, drop: DropMode) -> Map<String, Value> {
    map_openai_params_stt(&MapParams {
        non_default: &object(non_default),
        optional_params: &object(optional),
        drop_params: matches!(drop, DropMode::Call),
        global_drop_params: matches!(drop, DropMode::Global),
    })
    .expect("the mapped params")
}

#[test]
fn the_supported_transcription_params_are_listed_in_order() {
    assert_eq!(
        SUPPORTED_PARAMS,
        ["prompt", "response_format", "temperature", "language"]
    );
}

#[test]
fn the_supported_response_formats_are_the_three_groq_formats() {
    assert_eq!(SUPPORTED_RESPONSE_FORMATS, ["json", "verbose_json", "text"]);
}

#[test]
fn every_non_default_param_is_copied_over_the_existing_ones() {
    assert_eq!(
        mapped(
            r#"{"temperature":0,"language":"en"}"#,
            r#"{"prompt":"keep"}"#,
            DropMode::None
        ),
        object(r#"{"prompt":"keep","temperature":0,"language":"en"}"#)
    );
}

#[rstest]
#[case::json("json")]
#[case::verbose_json("verbose_json")]
#[case::text("text")]
fn a_supported_response_format_is_copied(#[case] format: &str) {
    let expected = Map::from_iter([("response_format".to_owned(), Value::from(format))]);
    assert_eq!(
        mapped(
            &format!(r#"{{"response_format":"{format}"}}"#),
            "{}",
            DropMode::None
        ),
        expected
    );
}

#[rstest]
#[case::call_flag(DropMode::Call)]
#[case::global_flag(DropMode::Global)]
fn either_drop_flag_drops_an_unsupported_response_format(#[case] drop: DropMode) {
    assert_eq!(
        mapped(r#"{"response_format":"srt","temperature":2}"#, "{}", drop),
        object(r#"{"temperature":2}"#)
    );
}

#[test]
fn neither_drop_flag_leaves_the_unsupported_format_failing() {
    let error = map_openai_params_stt(&MapParams {
        non_default: &object(r#"{"response_format":"srt"}"#),
        optional_params: &object("{}"),
        drop_params: false,
        global_drop_params: false,
    })
    .expect_err("the unsupported format");
    assert_eq!(error.status_code(), 400);
    assert_eq!(
        error.to_string(),
        "Groq doesn't support response_format=srt. To drop unsupported openai params from the call, set `litellm.drop_params = True`"
    );
}

#[test]
fn a_non_string_response_format_is_unsupported_too() {
    let error = map_openai_params_stt(&MapParams {
        non_default: &object(r#"{"response_format":3}"#),
        optional_params: &object("{}"),
        drop_params: false,
        global_drop_params: false,
    })
    .expect_err("the unsupported format");
    assert!(error.to_string().contains("response_format=3"));
}

#[test]
fn an_existing_optional_value_is_overwritten_by_the_non_default_one() {
    assert_eq!(
        mapped(r#"{"prompt":"new"}"#, r#"{"prompt":"old"}"#, DropMode::None),
        object(r#"{"prompt":"new"}"#)
    );
}

fn params(text: &str) -> Params {
    serde_json::from_str(text).expect("a params map")
}

#[test]
fn the_mapper_lists_groqs_supported_params() {
    let mapper = GroqSttMapper {
        global_drop_params: false,
    };
    assert_eq!(
        mapper.supported_openai_params("whisper-large-v3"),
        SUPPORTED_PARAMS.map(str::to_owned).to_vec()
    );
}

// get_optional_params_transcription passes only the call's drop_params, so litellm.drop_params rides on the mapper
#[rstest]
#[case::global_drop(true, false, Ok(r#"{"language":"en"}"#))]
#[case::call_drop(false, true, Ok(r#"{"language":"en"}"#))]
#[case::no_drop(false, false, Err(400_u16))]
fn the_mapper_drops_srt_under_either_flag(
    #[case] global_drop_params: bool,
    #[case] drop_params: bool,
    #[case] expected: Result<&str, u16>,
) {
    let mapper = GroqSttMapper { global_drop_params };
    let mapped = mapper.map_openai_params(
        &params(r#"{"language":"en","response_format":"srt"}"#),
        Params::new(),
        "whisper-large-v3",
        drop_params,
    );
    match expected {
        Ok(text) => assert_eq!(mapped.expect("the mapped params"), params(text)),
        Err(status) => assert_eq!(mapped.expect_err("srt is refused").status_code, status),
    }
}

#[test]
fn the_mapper_keeps_the_existing_params_under_the_new_ones() {
    let mapper = GroqSttMapper {
        global_drop_params: false,
    };
    let mapped = mapper
        .map_openai_params(
            &params(r#"{"response_format":"verbose_json"}"#),
            params(r#"{"prompt":"keep"}"#),
            "whisper-large-v3",
            false,
        )
        .expect("the mapped params");
    assert_eq!(
        mapped,
        params(r#"{"prompt":"keep","response_format":"verbose_json"}"#)
    );
}
