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
    use super::MistralEmbeddingConfig;
    use crate::openai_base_config::Object;
    use serde_json::json;

    #[test]
    fn maps_only_encoding_format_and_preserves_null() {
        let request = Object::from_iter([
            (String::from("encoding_format"), json!(null)),
            (String::from("user"), json!("actor")),
            (String::from("dimensions"), json!(3_i32)),
        ]);
        let mut target = Object::new();
        MistralEmbeddingConfig::map_openai_params(&request, &mut target);
        assert_eq!(
            target,
            Object::from_iter([(String::from("encoding_format"), json!(null))])
        );
    }

    #[test]
    fn empty_request_leaves_the_target_unchanged() {
        let mut target = Object::new();
        MistralEmbeddingConfig::map_openai_params(&Object::new(), &mut target);
        assert!(target.is_empty());
    }
}
