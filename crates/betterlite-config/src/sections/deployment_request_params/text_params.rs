use indexmap::IndexMap;

use crate::sections::settings::JsonValue;

mod tests;

// the text completion options a deployment sets beneath the caller's own
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TextDefaults {
    pub best_of: Option<i64>,
    pub echo: Option<bool>,
    pub allowed_openai_params: Option<Vec<String>>,
}

impl TextDefaults {
    // router.py spreads the deployment's litellm_params beneath the caller's kwargs, so a caller value wins, false and [] included
    pub fn fill(&self, kwargs: &mut IndexMap<String, JsonValue>) {
        let allowed = self.allowed_openai_params.clone().map(JsonValue::from);
        let configured = [
            ("best_of", self.best_of.map(JsonValue::from)),
            ("echo", self.echo.map(JsonValue::Bool)),
            ("allowed_openai_params", allowed),
        ];
        for (name, value) in configured {
            if let Some(default) = value
                && kwargs.get(name).is_none_or(JsonValue::is_null)
            {
                kwargs.insert(name.to_owned(), default);
            }
        }
    }
}
