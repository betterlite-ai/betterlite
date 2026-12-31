use betterlite_models::decisions::Json;

use super::{Arguments, SdkError, Stores};

impl Arguments {
    // Authorization must see the SDK's final registry overlay before it selects an account.
    pub(super) fn search_credentials(&mut self, stores: &Stores) -> Result<(), SdkError> {
        if let Some(id) = &self.vector_store_id {
            self.params
                .insert("vector_store_id".to_owned(), Json::Text(id.clone()));
            self.params
                .extend(stores.registry.credentials_for_vector_store(id));
        }
        for field in ["vertex_credentials", "vertex_ai_credentials"] {
            if let Some(value @ Json::Object(_)) = self.params.get_mut(field) {
                *value = Json::Text(serde_json::to_string(value)?);
            }
        }
        Ok(())
    }
}
