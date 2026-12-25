use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_guardrails::prompt_injection::error::PromptInjectionError;
use betterlite_guardrails::prompt_injection::hook::InjectionJudge;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::RouterError;
use indexmap::IndexMap;

use crate::app::guardrails::policy_tools::completion::answer_body;

// llm_router.acompletion on the proxy's own router: no HTTP request back to the proxy, so the judge call runs no proxy hook
pub(super) struct RouterJudge {
    pub(super) completion: RouterCompletion,
}

impl RouterJudge {
    async fn ask(
        &self,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<Option<String>, RouterError> {
        let request = RequestMap::from([
            (String::from("model"), Json::Text(model.to_owned())),
            (
                String::from("messages"),
                Json::List(vec![
                    message("system", system_prompt),
                    message("user", user_prompt),
                ]),
            ),
        ]);
        let answer = Box::pin(self.completion.acompletion(request)).await?;
        // a stream is not a ModelResponse, so LiteLLM finds no attack in it
        let Some(body) = answer_body(answer).await else {
            return Ok(None);
        };
        Ok(first_choice_text(&body))
    }
}

// one moderation call's judge: the router when llm_api_check built one; without it the detector never asks
pub(super) struct CallJudge<'call> {
    pub(super) router: Option<&'call RouterJudge>,
    // PromptInjectionError::Judge carries no router error, so the hook reads the router's own exception back from here
    pub(super) failure: Mutex<Option<RouterError>>,
}

#[async_trait]
impl InjectionJudge for CallJudge<'_> {
    async fn complete(
        &self,
        model: &str,
        system_prompt: &str,
        user_prompt: &str,
    ) -> Result<Option<String>, PromptInjectionError> {
        let Some(router) = self.router else {
            return Ok(None);
        };
        router
            .ask(model, system_prompt, user_prompt)
            .await
            .map_err(|error| {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                PromptInjectionError::Judge
            })
    }
}

fn message(role: &str, content: &str) -> Json {
    Json::Object(IndexMap::from([
        (String::from("role"), Json::Text(role.to_owned())),
        (String::from("content"), Json::Text(content.to_owned())),
    ]))
}

// response.choices[0].message.content, read only when it is text
fn first_choice_text(body: &Json) -> Option<String> {
    let Json::Object(fields) = body else {
        return None;
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return None;
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return None;
    };
    let Some(Json::Object(reply)) = choice.get("message") else {
        return None;
    };
    let Some(Json::Text(content)) = reply.get("content") else {
        return None;
    };
    Some(content.clone())
}
