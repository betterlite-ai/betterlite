use std::slice;
use std::sync::Arc;
use std::time::Duration;

use betterlite_bedrock::aws_settings::AUTHENTICATION_PARAMS;
use betterlite_bedrock::bedrock_embedding_io::credentials::ManagedRegionWorker;
use betterlite_bedrock::bedrock_embedding_io::response::transform_response;
use betterlite_bedrock::bedrock_embedding_io::transport::Timeout;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::embedding_call::error::EmbeddingCallError;
use betterlite_bedrock::embedding_call::plan::{EmbeddingPlan as BedrockPlan, plan};
use betterlite_bedrock::embedding_call::sign::{AsyncSigningInput, sign_owned};
use betterlite_bedrock::embedding_call::{Clock, EmbeddingCall, EmbeddingEnvironment, ParamMap};
use betterlite_bedrock::nova_embeddings::request::map_openai_params as nova_options;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_bedrock::titan_embeddings::{cohere, multimodal, v2};
use betterlite_prompts::arguments::json::Object;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use futures_util::FutureExt as _;
use secrecy::SecretString;
use serde_json::value::to_raw_value;

use super::embedding_options;
use super::{
    CallError, EmbeddingPlan, Extra, Json, Mode, Params, Providers, Reply, send_embedding,
};

pub(super) struct Bedrock {
    clock: Arc<dyn Clock>,
    worker: ManagedRegionWorker,
    chain: AwsCredentialChain,
    signing: AwsSigningExecutor,
}

fn options(model: &str, args: &Extra) -> Result<ParamMap, serde_json::Error> {
    let standard = embedding_options(args, &["dimensions", "encoding_format"]);
    let standard_fields = serde_json::from_value(serde_json::to_value(standard)?)?;
    let names =
        "model_id input_type normalize truncate embedding_types output_dimension embeddingTypes";
    let mut allowed = AUTHENTICATION_PARAMS.to_vec();
    allowed.extend(names.split_whitespace());
    let mut native: Object =
        serde_json::from_value(serde_json::to_value(embedding_options(args, &allowed))?)?;
    if model.contains("amazon.titan-embed-text-v2:0") {
        native = v2::map_openai_params(&standard_fields, native);
    } else if model.contains("amazon.titan-embed-image-v1") {
        native = multimodal::map_openai_params(&standard_fields, native);
    } else if model.contains("cohere.embed") {
        native = cohere::map_openai_params(&standard_fields, native);
    } else if model.to_ascii_lowercase().contains("nova") {
        let fields = serde_json::from_value(serde_json::to_value(standard_fields)?)?;
        let options = serde_json::from_value(serde_json::to_value(native)?)?;
        native = serde_json::from_value(serde_json::to_value(nova_options(&fields, options))?)?;
    }
    native
        .into_iter()
        .map(|(key, value)| to_raw_value(&value).map(|raw| (key, raw)))
        .collect()
}

impl Providers {
    fn bedrock_runtime(&self) -> Result<Bedrock, CallError> {
        let chain = AwsCredentialChain::from_environment(
            self.tables.environment.clone(),
            &self.client,
            Arc::new(SecretLookup::environment_only()),
        )
        .map_err(Box::new)?;
        let worker = ManagedRegionWorker::new()
            .map_err(|error| Box::new(EmbeddingCallError::from(error)))?;
        Ok(Bedrock {
            clock: Arc::clone(&self.signing_clock),
            worker,
            chain,
            signing: AwsSigningExecutor::default(),
        })
    }

    fn bedrock_call<'a>(
        &'a self,
        params: &'a Params,
        args: &Extra,
        headers: &'a [(String, String)],
        token: Option<&'a SecretString>,
    ) -> Result<EmbeddingCall<'a>, CallError> {
        Ok(EmbeddingCall {
            model: &params.model,
            input: slice::from_ref(&params.input),
            optional_params: options(&params.model, args)?,
            api_base: params.api_base.as_deref(),
            extra_headers: Some(headers),
            api_key: params.api_key.as_ref(),
            timeout: Some(Timeout::Seconds(params.timeout)),
            aembedding: true,
            drop_params: false,
            environment: EmbeddingEnvironment {
                variables: &self.tables.environment,
                runtime_endpoint: self
                    .tables
                    .environment
                    .get("AWS_BEDROCK_RUNTIME_ENDPOINT")
                    .map(String::as_str),
                bearer_token: token,
            },
        })
    }

    pub(super) async fn bedrock(&self, params: &Params, args: &Extra) -> Result<Reply, CallError> {
        let runtime = self
            .bedrock
            .get_or_try_init(|| async { self.bedrock_runtime() })
            .await?;
        let mut headers = params.headers.clone().unwrap_or_default();
        headers.extend(params.extra_headers.clone().unwrap_or_default());
        let extra: Vec<_> = headers.into_iter().collect();
        let token = self
            .tables
            .environment
            .get("AWS_BEARER_TOKEN_BEDROCK")
            .cloned()
            .map(SecretString::from);
        let mut call = self.bedrock_call(params, args, &extra, token.as_ref())?;
        let planned = plan(
            &mut call,
            &runtime.chain.secrets,
            &runtime.worker,
            &runtime.chain,
        );
        let mut prepared = planned.boxed().await.map_err(Box::new)?;
        let signing = runtime.signed(&mut prepared, params, extra, token);
        let request = signing.boxed().await.map_err(Box::new)?;
        let reply = self.bedrock_reply(&request, &prepared, &params.input);
        reply.boxed().await
    }

    async fn bedrock_reply(
        &self,
        request: &EmbeddingPlan,
        prepared: &BedrockPlan,
        input: &str,
    ) -> Result<Reply, CallError> {
        let raw = send_embedding(&self.client, request)
            .await
            .map_err(Box::new)?;
        if prepared.data.is_some() {
            return self.cohere_reply(raw, &prepared.model, input).await;
        }
        let body = serde_json::from_value(serde_json::to_value(raw)?)?;
        let response = transform_response(
            &[body],
            &prepared.model,
            prepared.provider,
            prepared.asynchronous,
            prepared.batch.as_deref(),
        )
        .map_err(|error| Box::new(EmbeddingCallError::from(error)))?;
        Ok(serde_json::from_value(serde_json::to_value(response)?)?)
    }
}

impl Bedrock {
    async fn signed(
        &self,
        prepared: &mut BedrockPlan,
        params: &Params,
        extra_headers: Vec<(String, String)>,
        configured_bearer: Option<SecretString>,
    ) -> Result<EmbeddingPlan, EmbeddingCallError> {
        // The semantic call always contains one text. Sign the same ordered fields send_embedding serializes.
        let first = prepared
            .data
            .as_ref()
            .or_else(|| prepared.batch.as_ref()?.first())
            .ok_or(EmbeddingCallError::Unmapped)?;
        let data: Extra = serde_json::from_value(serde_json::to_value(first)?)?;
        let signing = AsyncSigningInput {
            endpoint_url: prepared.endpoint_url.clone(),
            body: serde_json::to_vec(&data)?,
            credentials: prepared.credentials.take(),
            region: prepared.region.clone(),
            extra_headers,
            api_key: params.api_key.clone(),
            configured_bearer,
            clock: Arc::clone(&self.clock),
        };
        let signed = self.signing.run(move || sign_owned(signing)).await??;
        let timeout = Duration::try_from_secs_f64(params.timeout).map_err(|_error| {
            EmbeddingCallError::Timeout {
                seconds: params.timeout,
            }
        })?;
        Ok(EmbeddingPlan {
            url: signed.url,
            headers: signed.headers.into_iter().collect(),
            data,
            input: Json::Text(params.input.clone()),
            timeout,
            mode: Mode::Async,
        })
    }
}
