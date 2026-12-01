use serde::Serialize;

// ProviderInfo: one provider of litellm.provider_list and the fields its config needs
#[derive(Debug, Serialize)]
pub struct ProviderInfo {
    pub name: String,
    pub fields: Vec<ProviderField>,
}

// ProviderField, LiteLLM's TypedDict: every value is a string
#[derive(Debug, Serialize)]
pub struct ProviderField {
    pub field_name: &'static str,
    pub field_type: &'static str,
    pub field_description: &'static str,
    pub field_value: &'static str,
}
