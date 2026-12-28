use std::time::Duration;

use betterlite_openai::openai_base_config::Headers;
use betterlite_openai::voyage_embedding::{self, VoyageEmbeddingVariant};
use secrecy::ExposeSecret as _;

use super::{
    CallError, EmbeddingPlan, Extra, Json, Mode, Params, Providers, Reply, embedding_options,
    send_embedding,
};

impl Providers {
    pub(super) async fn voyage(&self, params: &Params, args: &Extra) -> Result<Reply, CallError> {
        let config = self.family_settings().map_err(Box::new)?;
        let key = params.api_key.as_ref().or(config.voyage.api_key.as_ref());
        let authorization =
            voyage_embedding::voyage_credentials(key.map(ExposeSecret::expose_secret), |name| {
                self.tables.environment.get(name).cloned()
            });
        let variant = VoyageEmbeddingVariant::for_model(&params.model);
        let input = Json::Text(params.input.clone());
        let mut names = vec![
            "dimensions",
            "input_type",
            "truncation",
            "output_dtype",
            "output_dimension",
        ];
        if variant != VoyageEmbeddingVariant::Multimodal {
            names.extend(["encoding_format", "enable_auto_chunking", "chunk_size"]);
        }
        let options =
            serde_json::from_value(serde_json::to_value(embedding_options(args, &names))?)?;
        let data = voyage_embedding::request(
            &params.model,
            serde_json::to_value(&input)?,
            &options,
            variant,
        );
        let plan = EmbeddingPlan {
            url: voyage_embedding::endpoint(params.api_base.as_deref(), variant),
            headers: Headers::from([("Authorization".to_owned(), authorization)]),
            data: serde_json::from_value(data)?,
            input,
            timeout: Duration::try_from_secs_f64(params.timeout)?,
            mode: Mode::Async,
        };
        let raw = send_embedding(&self.client, &plan)
            .await
            .map_err(Box::new)?;
        Ok(serde_json::from_value(serde_json::to_value(raw)?)?)
    }
}
