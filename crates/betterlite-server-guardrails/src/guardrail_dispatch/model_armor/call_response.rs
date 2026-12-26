use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::model_armor::decisions::model_response::{
    CallResponse, ModelResponse, ResponseChoice,
};

pub(super) fn parse(body: &GuardrailValue) -> CallResponse {
    let GuardrailValue::Object(fields) = body else {
        return CallResponse::Other;
    };
    if !fields.contains_key("choices") {
        return CallResponse::Other;
    }
    match serde_json::to_string(body).and_then(|text| serde_json::from_str::<ModelResponse>(&text))
    {
        Ok(model) => CallResponse::Model(model),
        Err(_error) => CallResponse::Other,
    }
}

pub(super) fn write_back(body: &mut GuardrailValue, response: &CallResponse) {
    let CallResponse::Model(model) = response else {
        return;
    };
    let GuardrailValue::Object(fields) = body else {
        return;
    };
    let Some(GuardrailValue::Array(choices)) = fields.get_mut("choices") else {
        return;
    };
    for (choice, updated) in choices.iter_mut().zip(&model.choices) {
        apply_choice(choice, updated);
    }
}

fn apply_choice(choice: &mut GuardrailValue, updated: &ResponseChoice) {
    let ResponseChoice::Complete(complete) = updated else {
        return;
    };
    if complete.message.content.is_empty() {
        return;
    }
    let GuardrailValue::Object(choice_fields) = choice else {
        return;
    };
    let Some(GuardrailValue::Object(message)) = choice_fields.get_mut("message") else {
        return;
    };
    let Some(content) = message.get_mut("content") else {
        return;
    };
    if let GuardrailValue::Text(text) = content
        && !text.is_empty()
    {
        text.clone_from(&complete.message.content);
    }
}
