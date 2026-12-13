use crate::openai_base_config::Object;
use serde::Serialize;

#[derive(Debug, Default, Serialize)]
pub struct MistralEmbeddingConfig(Object);

impl MistralEmbeddingConfig {
    pub const SUPPORTED_PARAMS: [&'static str; 1] = ["encoding_format"];

    pub fn map_openai_params(request: &Object, target: &mut Object) {
        for name in Self::SUPPORTED_PARAMS {
            if let Some(value) = request.get(name) {
                target.insert(name.to_owned(), value.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_only_encoding_format_and_keeps_an_explicit_null() {
        let mut target = Object::new();
        let request: Object = serde_json::from_str(r#"{"user":1,"encoding_format":null}"#).unwrap();
        MistralEmbeddingConfig::map_openai_params(&request, &mut target);
        assert_eq!(target.len(), 1);
        assert!(target.get("encoding_format").unwrap().is_null());
    }
}
