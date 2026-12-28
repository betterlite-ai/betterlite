use std::time::Duration;

use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_provider::data_cloud_dispatch::call::{EmbeddingCall, EmbeddingReply};
use betterlite_provider::data_cloud_dispatch::context::{DispatchGlobals, EnvironmentSource};
use betterlite_provider::data_cloud_dispatch::embed::{EmbeddingContext, dispatch};
use betterlite_provider::data_cloud_dispatch::oauth::OauthM2m;
use betterlite_provider::data_cloud_dispatch::select::EmbeddingConfig;
use betterlite_provider::data_cloud_dispatch::transport::Pooled;
use betterlite_provider::oci_common::SystemClock;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;

use super::{CallError, Extra, Params, Providers, Reply, embedding_options};

impl Providers {
    pub(super) async fn cloud_embedding(
        &self,
        params: &Params,
        args: &Extra,
        config: EmbeddingConfig,
    ) -> Result<Reply, CallError> {
        let transport = Pooled {
            client: &self.client,
        };
        let local = SecretLookup::environment_only();
        let env = EnvironmentSource {
            secrets: self
                .runtimes
                .get()
                .and_then(|runtime| runtime.secrets.as_deref())
                .unwrap_or(&local),
            environment: &self.tables.environment,
        };
        let context = EmbeddingContext {
            globals: DispatchGlobals {
                api_base: self.global_base.as_deref(),
                api_key: self.azure.globals.api_key.as_ref(),
                databricks_key: None,
                headers: None,
            },
            env,
            transport: &transport,
            tokens: &OauthM2m {
                transport: &transport,
            },
            clock: &SystemClock,
        };
        let call = cloud_call(params, args, config)?;
        let response = dispatch(&call, config, &context)
            .boxed()
            .await
            .map_err(Box::new)?;
        let embedding = match response {
            EmbeddingReply::Databricks(reply) | EmbeddingReply::Oci(reply) => *reply,
            EmbeddingReply::Snowflake(reply) => reply.response,
        };
        Ok(serde_json::from_value(serde_json::to_value(embedding)?)?)
    }
}

fn cloud_call(
    params: &Params,
    args: &Extra,
    config: EmbeddingConfig,
) -> Result<EmbeddingCall, CallError> {
    let names: &[&str] = match config {
        EmbeddingConfig::Databricks => &["instruction", "user_agent", "databricks_user_agent"],
        EmbeddingConfig::Snowflake => &["account_id"],
        EmbeddingConfig::Oci => &[
            "dimensions",
            "input_type",
            "truncate",
            "outputDimensions",
            "oci_serving_mode",
            "oci_endpoint_id",
            "oci_region",
            "oci_user",
            "oci_fingerprint",
            "oci_tenancy",
            "oci_key",
            "oci_key_file",
            "oci_compartment_id",
        ],
    };
    Ok(EmbeddingCall {
        model: params.model.clone(),
        input: PromptJson::Text(params.input.clone()),
        optional_params: serde_json::from_value(serde_json::to_value(embedding_options(
            args, names,
        ))?)?,
        litellm_params: Object::new(),
        api_key: params.api_key.clone(),
        api_base: params.api_base.clone(),
        headers: params.headers.clone(),
        timeout: Duration::try_from_secs_f64(params.timeout)?,
    })
}
