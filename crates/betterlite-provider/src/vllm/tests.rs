#![cfg(test)]

use std::any::type_name;

use betterlite_openai::hosted_vllm::chat::ChatConfig;
use betterlite_openai::hosted_vllm::passthrough::error::{ENGINE_MISSING_MESSAGE, ENGINE_STATUS};

use super::VllmConfig;
use super::completion::ENGINE_ERROR;

#[test]
fn vllm_config_is_the_hosted_vllm_chat_config() {
    assert_eq!(type_name::<VllmConfig>(), type_name::<ChatConfig>());
}

#[test]
fn the_engine_path_answers_not_supported() {
    assert_eq!(ENGINE_ERROR.status(), Some(ENGINE_STATUS));
    assert_eq!(ENGINE_STATUS, 400);
    assert_eq!(ENGINE_ERROR.to_string(), ENGINE_MISSING_MESSAGE);
    assert_eq!(ENGINE_MISSING_MESSAGE, "No module named 'vllm'");
}
