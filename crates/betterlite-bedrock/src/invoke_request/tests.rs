#![cfg(test)]
#![allow(
    clippy::cognitive_complexity,
    clippy::shadow_unrelated,
    clippy::too_many_lines,
    reason = "each case function reads as one request scenario end to end"
)]

mod support;

use betterlite_config::sections::bedrock_invoke_request::values::CohereValues;
use betterlite_config::sections::bedrock_legacy_models::families::{AnthropicValues, Resolved};
use betterlite_models::decisions::Json as ClassJson;
use betterlite_prompts::arguments::json::Json;
use betterlite_prompts::error::FactoryError;
use rstest::rstest;

use crate::aws_settings::AUTHENTICATION_PARAMS;
use crate::invoke_primitives::prompt::ConversionError;
use crate::invoke_request::defaults::CohereDefaults;
use crate::invoke_request::error::{InvokeError, PreparationError};
use crate::legacy_models::family::{AttributeKind, ClassAttribute};
use support::{Outcome, Setup, call, json, run};

const COHERE_FIELDS: [&str; 14] = [
    "documents",
    "search_queries_only",
    "preamble",
    "max_tokens",
    "temperature",
    "p",
    "k",
    "prompt_truncation",
    "frequency_penalty",
    "presence_penalty",
    "seed",
    "return_prompt",
    "stop_sequences",
    "raw_prompting",
];

fn request_setup_order() {
    let mut input = call(
        "ai21.j2",
        r#"{"stream":true,"maxTokens":null,"topP":0.9}"#,
        r#"{"hf_model_name":"local/alias","custom_prompt_dict":{"local/alias":{"roles":{"user":{"pre_message":"[","post_message":"]"}}}}}"#,
    );
    for key in AUTHENTICATION_PARAMS {
        input
            .optional_params
            .insert(key.to_owned(), Json::Text("credential".to_owned()));
    }
    let outcome = run(&mut input, &Setup::default());
    // The alias names no provider, so the ai21 family and the alias template both had to be read.
    assert_eq!(
        outcome.body(),
        &json(r#"{"prompt":"[hello]","maxTokens":null,"topP":0.9}"#)
    );
    assert!(!outcome.optional_params.contains_key("stream"));
    assert!(
        AUTHENTICATION_PARAMS
            .iter()
            .all(|key| outcome.optional_params.contains_key(*key))
    );
    assert!(!outcome.litellm_params.contains_key("custom_prompt_dict"));
    assert_eq!(
        outcome.litellm_params.get("hf_model_name"),
        Some(&Json::Text("local/alias".to_owned()))
    );

    // A falsey custom_prompt_dict counts as absent, so the provider's own conversion runs.
    for params in [
        r#"{"custom_prompt_dict":{}}"#,
        r#"{"custom_prompt_dict":0}"#,
        r#"{"custom_prompt_dict":null}"#,
        "{}",
    ] {
        let mut input = call("ai21.j2", "{}", params);
        let outcome = run(&mut input, &Setup::default());
        assert_eq!(outcome.body(), &json(r#"{"prompt":"hello"}"#));
        assert!(!outcome.litellm_params.contains_key("custom_prompt_dict"));
    }

    // Stream is popped whatever its value, and a non-bool one never re-enters the body.
    let mut input = call("cohere.command-text-v14", r#"{"stream":1}"#, "{}");
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(outcome.body(), &json(r#"{"prompt":"hello"}"#));
    assert!(!outcome.optional_params.contains_key("stream"));

    // A conversion error stops every family dispatch before it starts, Nova and OpenAI included.
    for model in [
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        "amazon.nova-pro-v1:0",
        "openai.gpt-oss-120b-1:0",
    ] {
        let mut input = call(
            model,
            r#"{"stream":true,"max_tokens":64}"#,
            &format!(r#"{{"custom_prompt_dict":{{"{model}":{{"roles":{{"user":{{}}}}}}}}}}"#),
        );
        input.messages = serde_json::from_str(&format!(
            r#"[{{"role":"user","content":"{}"}}]"#,
            "a".repeat(70_000)
        ))
        .expect("the oversized messages parse");
        let outcome = run(&mut input, &Setup::default());
        assert!(
            matches!(
                outcome.error(),
                InvokeError::Preparation(PreparationError::Prompt(ConversionError::Factory(
                    FactoryError::InputLimit(_)
                )))
            ),
            "{model}"
        );
        assert!(!outcome.optional_params.contains_key("stream"), "{model}");
        assert!(
            !outcome.litellm_params.contains_key("custom_prompt_dict"),
            "{model}"
        );
    }
}

fn classic_defaults() -> Resolved {
    Resolved {
        ai21: serde_json::from_str(r#"{"maxTokens":11,"temperature":0.5,"stopSequences":["END"]}"#)
            .expect("the ai21 defaults parse"),
        cohere: serde_json::from_str(r#"{"max_tokens":55}"#).expect("the cohere defaults parse"),
        llama: serde_json::from_str(r#"{"maxTokenCount":44,"topP":0.8}"#)
            .expect("the llama defaults parse"),
        mistral: serde_json::from_str(r#"{"max_tokens":22,"top_p":0.9,"stop":["STOP"]}"#)
            .expect("the mistral defaults parse"),
        titan: serde_json::from_str(r#"{"maxTokenCount":33,"temperature":0.7}"#)
            .expect("the titan defaults parse"),
        anthropic: AnthropicValues::default(),
    }
}

fn classic_body_defaults() {
    let setup = Setup {
        classic: classic_defaults(),
        cohere: CohereDefaults::default(),
        builtin_cache: true,
    };

    // An inference value wins, an explicit null included; absent keys take the class value.
    let mut input = call(
        "ai21.j2",
        r#"{"maxTokens":null,"topP":0.1,"prompt":"caller"}"#,
        "{}",
    );
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(
            r#"{"prompt":"caller","maxTokens":null,"topP":0.1,"temperature":0.5,"stopSequences":["END"]}"#,
        )
    );

    let mut input = call("ai21.j2", r#"{"maxTokens":1}"#, "{}");
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(r#"{"prompt":"hello","maxTokens":1,"temperature":0.5,"stopSequences":["END"]}"#)
    );

    let mut input = call(
        "mistral.mistral-7b-instruct-v0:2",
        r#"{"max_tokens":3,"prompt":"caller"}"#,
        "{}",
    );
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(r#"{"prompt":"caller","max_tokens":3,"top_p":0.9,"stop":["STOP"]}"#)
    );

    for model in [
        "meta.llama3-8b-instruct-v1:0",
        "deepseek_r1/deepseek-r1-7b-instruct",
        "llama/arn:aws:bedrock:us-east-1:123456789012:imported-model/abc",
    ] {
        let mut input = call(model, r#"{"prompt":"caller"}"#, "{}");
        let outcome = run(&mut input, &setup);
        assert_eq!(
            outcome.body(),
            &json(r#"{"prompt":"caller","maxTokenCount":44,"topP":0.8}"#),
            "{model}"
        );
    }

    // Titan keeps the generated text outside, whatever the inference carries.
    let mut input = call(
        "amazon.titan-text-express-v1",
        r#"{"inputText":"caller","maxTokenCount":5}"#,
        "{}",
    );
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(
            r#"{"inputText":"\n\nUser: hello\n\nBot: ","textGenerationConfig":{"inputText":"caller","maxTokenCount":5,"temperature":0.7}}"#,
        )
    );
}

fn cohere_body_shapes() {
    // Command-r emits message, then generated chat_history, which overrides the caller's.
    let mut input = call(
        "cohere.command-r-plus",
        r#"{"message":"caller","chat_history":["old"],"k":5}"#,
        "{}",
    );
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(
        outcome.body(),
        &json(r#"{"message":"caller","k":5,"chat_history":[]}"#)
    );

    // A matching custom template returns no chat history, so the key stays out of the body.
    let mut input = call(
        "cohere.command-r-plus",
        r#"{"max_tokens":3}"#,
        r#"{"custom_prompt_dict":{"cohere.command-r-plus":{"roles":{"user":{"pre_message":"<","post_message":">"}}}}}"#,
    );
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(
        outcome.body(),
        &json(r#"{"message":"<hello>","max_tokens":3}"#)
    );

    let defaults: CohereValues =
        serde_json::from_str(r#"{"preamble":"","seed":0,"max_tokens":7,"return_prompt":false}"#)
            .expect("the cohere defaults parse");
    let mut class = CohereDefaults::default();
    class.update(&defaults).expect("the cohere defaults apply");
    let setup = Setup {
        classic: Resolved::default(),
        cohere: class,
        builtin_cache: true,
    };
    let mut input = call("cohere.command-r-plus", r#"{"max_tokens":3}"#, "{}");
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(
            r#"{"message":"hello","max_tokens":3,"preamble":"","seed":0,"return_prompt":false,"chat_history":[]}"#,
        )
    );

    // invoke/ and region prefixes keep the cohere provider but leave the command-r branch.
    let mut input = call(
        "invoke/cohere.command-r-plus",
        r#"{"stream":true,"prompt":"caller"}"#,
        "{}",
    );
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(
        outcome.body(),
        &json(r#"{"prompt":"caller","stream":true}"#)
    );

    let mut input = call("us.cohere.command-r", r#"{"stream":false}"#, "{}");
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(outcome.body(), &json(r#"{"prompt":"hello"}"#));

    // The classic cohere class defaults apply only where inference lacks the key.
    let setup = Setup {
        classic: classic_defaults(),
        cohere: CohereDefaults::default(),
        builtin_cache: true,
    };
    let mut input = call("cohere.command-text-v14", r#"{"max_tokens":3}"#, "{}");
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(r#"{"prompt":"hello","max_tokens":3}"#)
    );
    let mut input = call("cohere.command-text-v14", "{}", "{}");
    let outcome = run(&mut input, &setup);
    assert_eq!(
        outcome.body(),
        &json(r#"{"prompt":"hello","max_tokens":55}"#)
    );
}

fn family_delegation() {
    // Claude gets the popped options, the caller's headers and the auth field, and filters the field itself.
    let mut input = call(
        "anthropic.claude-3-5-sonnet-20240620-v1:0",
        r#"{"max_tokens":64,"aws_access_key_id":"AKIAEXAMPLE","stream":true}"#,
        r#"{"custom_prompt_dict":{}}"#,
    );
    input.headers.insert(
        "anthropic-beta".to_owned(),
        "computer-use-2024-10-22".to_owned(),
    );
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(
        outcome.body(),
        &json(
            r#"{"anthropic_version":"bedrock-2023-05-31","max_tokens":64,"messages":[{"role":"user","content":[{"text":"hello","type":"text"}]}],"anthropic_beta":["computer-use-2024-10-22"]}"#,
        )
    );
    assert!(outcome.optional_params.contains_key("aws_access_key_id"));
    assert!(!outcome.optional_params.contains_key("stream"));
    assert!(!outcome.litellm_params.contains_key("custom_prompt_dict"));

    let mut input = call("amazon.nova-pro-v1:0", "{}", "{}");
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(
        outcome.body(),
        &json(
            r#"{"messages":[{"role":"user","content":[{"text":"hello"}]}],"inferenceConfig":{}}"#
        )
    );

    let mut input = call("twelvelabs.pegasus-1-2-v1:0", "{}", "{}");
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(outcome.body(), &json(r#"{"inputPrompt":"user: hello"}"#));

    let mut input = call("openai.gpt-oss-120b-1:0", r#"{"max_tokens":64}"#, "{}");
    let outcome = run(&mut input, &Setup::default());
    assert_eq!(
        outcome.body(),
        &json(
            r#"{"model":"openai.gpt-oss-120b-1:0","messages":[{"role":"user","content":"hello"}],"max_tokens":64}"#,
        )
    );
}

fn unknown_provider_case(model: &str) -> Outcome {
    let mut input = call(model, "{}", "{}");
    run(&mut input, &Setup::default())
}

fn unknown_provider() {
    let outcome = unknown_provider_case("unknown-model");
    let InvokeError::Preparation(PreparationError::Unknown(error)) = outcome.error() else {
        panic!(
            "the request should fail as unknown, got {:?}",
            outcome.error()
        );
    };
    assert_eq!(error.error.status_code, 404);
    assert_eq!(
        error.error.message,
        "Bedrock Invoke HTTPX: Unknown provider=None, model=unknown-model. Try calling via converse route - `bedrock/converse/<model>`."
    );

    for (model, provider) in [
        ("qwen2.5-coder", "qwen2"),
        ("qwen3-coder", "qwen3"),
        ("stability.sd3", "stability"),
        ("moonshot.kimi", "moonshot"),
    ] {
        let outcome = unknown_provider_case(model);
        let InvokeError::Preparation(PreparationError::Unknown(error)) = outcome.error() else {
            panic!("{model} should fail as unknown, got {:?}", outcome.error());
        };
        assert_eq!(error.error.status_code, 404);
        assert_eq!(
            error.error.message,
            format!(
                "Bedrock Invoke HTTPX: Unknown provider={provider}, model={model}. Try calling via converse route - `bedrock/converse/<model>`."
            )
        );
    }
}

fn falsey_cohere_settings() -> CohereValues {
    serde_json::from_str(
        r#"{"documents":[],"search_queries_only":false,"preamble":"","max_tokens":0,"temperature":0,"p":0,"k":0,"prompt_truncation":"","frequency_penalty":0,"presence_penalty":0,"seed":0,"return_prompt":false,"stop_sequences":[],"raw_prompting":false}"#,
    )
    .expect("the falsey settings parse")
}

fn cohere_class_defaults() {
    let mut defaults = CohereDefaults::default();
    assert!(defaults.get_config().is_empty());

    // A constructor writes every non-None value, explicit falsey ones included.
    defaults
        .update(&falsey_cohere_settings())
        .expect("the constructor applies");
    let config = defaults.get_config();
    assert_eq!(config.len(), COHERE_FIELDS.len());
    for name in COHERE_FIELDS {
        assert!(config.contains_key(name), "{name} is kept");
    }
    assert_eq!(
        config.get("preamble"),
        Some(&ClassAttribute::Value(ClassJson::Text(String::new())))
    );
    assert_eq!(
        config.get("seed"),
        Some(&ClassAttribute::Value(
            serde_json::from_str("0").expect("zero parses")
        ))
    );

    // The record is persistent: a later constructor overwrites only what it sets.
    defaults
        .update(
            &serde_json::from_str(r#"{"max_tokens":9,"preamble":"later"}"#)
                .expect("the newer settings parse"),
        )
        .expect("the newer constructor applies");
    let changed = defaults.get_config();
    assert_eq!(
        changed.get("max_tokens"),
        Some(&ClassAttribute::Value(
            serde_json::from_str("9").expect("nine parses")
        ))
    );
    assert_eq!(
        changed.get("seed"),
        Some(&ClassAttribute::Value(
            serde_json::from_str("0").expect("zero parses")
        ))
    );
    defaults
        .update(&CohereValues::default())
        .expect("an empty constructor applies");
    assert_eq!(defaults.get_config(), changed);

    // get_config keeps the single-underscore value and the descriptor, and drops the rest.
    defaults.attributes.insert(
        "__dunder__".to_owned(),
        ClassAttribute::Value(ClassJson::Text("hidden".to_owned())),
    );
    defaults.attributes.insert(
        "function".to_owned(),
        ClassAttribute::Special {
            kind: AttributeKind::Function,
        },
    );
    defaults.attributes.insert(
        "builtin".to_owned(),
        ClassAttribute::Special {
            kind: AttributeKind::Builtin,
        },
    );
    defaults.attributes.insert(
        "class_method".to_owned(),
        ClassAttribute::Special {
            kind: AttributeKind::ClassMethod,
        },
    );
    defaults.attributes.insert(
        "static_method".to_owned(),
        ClassAttribute::Special {
            kind: AttributeKind::StaticMethod,
        },
    );
    defaults
        .attributes
        .insert("none".to_owned(), ClassAttribute::Value(ClassJson::Null));
    defaults.attributes.insert(
        "_single".to_owned(),
        ClassAttribute::Value(ClassJson::Text("kept".to_owned())),
    );
    defaults.attributes.insert(
        "descriptor".to_owned(),
        ClassAttribute::Special {
            kind: AttributeKind::Descriptor,
        },
    );
    let filtered = defaults.get_config();
    for hidden in [
        "__dunder__",
        "function",
        "builtin",
        "class_method",
        "static_method",
        "none",
    ] {
        assert!(!filtered.contains_key(hidden), "{hidden} is dropped");
    }
    assert_eq!(
        filtered.get("_single"),
        Some(&ClassAttribute::Value(ClassJson::Text("kept".to_owned())))
    );
    assert_eq!(
        filtered.get("descriptor"),
        Some(&ClassAttribute::Special {
            kind: AttributeKind::Descriptor,
        })
    );

    // Two requests share the record, so the first constructor's values reach the second body.
    let mut shared = CohereDefaults::default();
    shared
        .update(
            &serde_json::from_str(r#"{"seed":0,"return_prompt":false}"#)
                .expect("the shared settings parse"),
        )
        .expect("the shared constructor applies");
    let setup = Setup {
        classic: Resolved::default(),
        cohere: shared,
        builtin_cache: true,
    };
    for _ in 0_i32..2_i32 {
        let mut input = call("cohere.command-r-plus", "{}", "{}");
        let outcome = run(&mut input, &setup);
        assert_eq!(
            outcome.body(),
            &json(r#"{"message":"hello","seed":0,"return_prompt":false,"chat_history":[]}"#)
        );
    }
}

#[rstest]
#[case::request_setup_order(request_setup_order)]
#[case::classic_body_defaults(classic_body_defaults)]
#[case::cohere_body_shapes(cohere_body_shapes)]
#[case::family_delegation(family_delegation)]
#[case::unknown_provider(unknown_provider)]
#[case::cohere_class_defaults(cohere_class_defaults)]
fn invoke_request_cases(#[case] case: fn()) {
    case();
}
