use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_prompts::arguments::shapes::{
    custom_tool_to_chat_shape, nested_custom_grammar, nested_to_flat_grammar,
};
use serde::{Deserialize, Serialize};

pub trait ServedModelLookup {
    fn is_recognized_model(&self, model: &str) -> bool;
    fn is_team_public_model(&self, model: &str) -> bool;
    fn matches_model_pattern(&self, model: &str) -> bool;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Chat,
    Responses,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub struct CursorResponsesCompatInput {
    pub body: Object,
}

#[derive(Debug)]
pub struct CursorResponsesCompatResult {
    pub dialect: Dialect,
    pub body: Object,
}

#[must_use]
pub fn parse_variant(model: &str) -> (&str, Option<&str>) {
    let stripped = model.strip_suffix("-fast").unwrap_or(model);
    if let Some((base, level)) = stripped.rsplit_once("-thinking-")
        && !base.is_empty()
        && matches!(
            level,
            "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        )
    {
        return (base, Some(level));
    }
    (stripped, None)
}

fn served(router: &dyn ServedModelLookup, model: &str) -> bool {
    router.is_recognized_model(model)
        || router.is_team_public_model(model)
        || router.matches_model_pattern(model)
}

impl CursorResponsesCompatInput {
    #[must_use]
    pub fn dialect(&self) -> Dialect {
        let messages = self.body.get("messages");
        if matches!(messages,Some(Json::List(items)) if !items.is_empty())
            || (messages.is_some() && !self.body.contains_key("input"))
        {
            Dialect::Chat
        } else {
            Dialect::Responses
        }
    }

    pub fn resolve(&mut self, lookup: Option<&dyn ServedModelLookup>) -> bool {
        let (Some(router), Some(Json::Text(model))) = (lookup, self.body.get("model")) else {
            return false;
        };
        if served(router, model) {
            return false;
        }
        let (base, level) = parse_variant(model);
        if base == model || !served(router, base) {
            return false;
        }
        let effort = level.map(str::to_owned);
        self.body
            .insert("model".to_owned(), Json::Text(base.to_owned()));
        if let Some(value) = effort {
            self.add_effort(value);
        }
        true
    }

    fn add_effort(&mut self, effort: String) {
        match self.dialect() {
            Dialect::Chat => {
                self.body
                    .entry("reasoning_effort".to_owned())
                    .or_insert(Json::Text(effort));
            }
            Dialect::Responses => {
                let key = "effort".to_owned();
                if let Some(Json::Object(reasoning)) = self.body.get_mut("reasoning") {
                    if !reasoning.get(&key).is_some_and(Json::is_truthy) {
                        reasoning.insert(key, Json::Text(effort));
                    }
                } else {
                    let fields = Object::from([(key, Json::Text(effort))]);
                    self.body
                        .insert("reasoning".to_owned(), Json::Object(fields));
                }
            }
        }
    }

    #[must_use]
    pub fn normalize(mut self, dialect: Dialect) -> CursorResponsesCompatResult {
        if dialect == Dialect::Responses {
            self.body.shift_remove("stream_options");
        }
        if let Some(Json::List(tools)) = self.body.get_mut("tools") {
            for tool in tools {
                convert(tool, dialect);
            }
        }
        if let Some(choice) = self.body.get_mut("tool_choice") {
            convert(choice, dialect);
        }
        CursorResponsesCompatResult {
            dialect,
            body: self.body,
        }
    }
}

fn convert(tool: &mut Json, dialect: Dialect) {
    let Json::Object(fields) = tool else {
        return;
    };
    let Some(kind) = fields.get("type").and_then(Json::as_str) else {
        return;
    };
    let keys: &[&str] = match kind {
        "custom" => &["name", "description", "format"],
        "function" => &["name", "description", "parameters", "strict"],
        _ => return,
    };
    let nested = fields.get(kind).and_then(Json::as_object);
    let mut payload = Object::new();
    for &key in keys {
        if let Some(value) = nested
            .and_then(|inner| inner.get(key))
            .or_else(|| fields.get(key))
        {
            payload.insert(key.to_owned(), value.clone());
        }
    }
    if !payload.contains_key("name") {
        return;
    }
    if let Some(Json::Object(format)) = payload.get_mut("format") {
        grammar(format, dialect);
    }
    let mut result = Object::from([("type".to_owned(), Json::Text(kind.to_owned()))]);
    match dialect {
        Dialect::Chat => {
            result.insert(kind.to_owned(), Json::Object(payload));
        }
        Dialect::Responses => result.extend(payload),
    }
    if result != *fields {
        *fields = result;
    }
}

fn grammar(format: &mut Object, dialect: Dialect) {
    match dialect {
        Dialect::Chat => *format = custom_tool_to_chat_shape(format),
        Dialect::Responses => {
            if let Some(nested) = nested_custom_grammar(format) {
                *format = nested_to_flat_grammar(nested);
            }
        }
    }
}
