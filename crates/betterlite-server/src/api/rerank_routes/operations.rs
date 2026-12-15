use std::collections::BTreeMap;
use std::future::Future;

use betterlite_config::sections::{cohere_rerank_settings, jina_infinity_rerank};
use betterlite_core::api::rerank_provider_plan::dispatch::{
    OptionsRequest, Params, RerankOperations, SendRequest,
};
use betterlite_core::api::rerank_provider_plan::selection::SelectedConfig;
use betterlite_core::embedding_rerank_providers::RerankConfig;
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::logging_state::LoggingState;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_operations::choice::{
    FamilyChoice, family_choice, map_with, optional_params, refusal, watsonx,
};
use betterlite_provider::api::rerank_operations::send::send_via;
use betterlite_provider::embedding_rerank_providers::rerank::FamilyRerankConfig;
use betterlite_provider::nvidia_nim_rerank::{NvidiaNimRerankSelection, select_rerank_config};
use betterlite_redact::secret::Redactor;

use self::hosted::{HostedVllmConfig, map_hosted};

pub(super) mod hosted;

// B1013's provider mappings, the way the Python package's Operations answers them
pub(crate) struct ProxyOperations<'call> {
    environment: &'call BTreeMap<String, String>,
    cohere: &'call cohere_rerank_settings::Settings,
    host: &'call jina_infinity_rerank::Settings,
    client: ProxiedClient,
    redactor: &'call Redactor,
}

impl<'call> ProxyOperations<'call> {
    pub(crate) const fn new(
        environment: &'call BTreeMap<String, String>,
        cohere: &'call cohere_rerank_settings::Settings,
        host: &'call jina_infinity_rerank::Settings,
        client: ProxiedClient,
        redactor: &'call Redactor,
    ) -> Self {
        Self {
            environment,
            cohere,
            host,
            client,
            redactor,
        }
    }

    fn family(&self, kind: RerankConfig) -> FamilyRerankConfig<'_> {
        FamilyRerankConfig {
            config: kind,
            cohere: self.cohere,
            host: self.host,
            environment: self.environment,
        }
    }

    const fn hosted(&self) -> HostedVllmConfig<'_> {
        HostedVllmConfig {
            environment: self.environment,
        }
    }

    async fn send_config(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>> {
        if request.config == SelectedConfig::Watsonx {
            return watsonx::send(
                self.environment,
                &self.client,
                self.redactor,
                request,
                logging,
            )
            .await;
        }
        match family_choice(request.config, request.provider) {
            FamilyChoice::Family(kind) => {
                let config = self.family(kind);
                send_via(&config, request, logging, &self.client, self.redactor).await
            }
            FamilyChoice::HostedVllm => {
                let config = self.hosted();
                send_via(&config, request, logging, &self.client, self.redactor).await
            }
            FamilyChoice::Nvidia => match select_rerank_config(request.model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    send_via(&selected, request, logging, &self.client, self.redactor).await
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    send_via(&selected, request, logging, &self.client, self.redactor).await
                }
            },
            FamilyChoice::Refused(kind) => {
                Err(Box::new(refusal(request.model, request.provider, kind)))
            }
        }
    }
}

impl RerankOperations for ProxyOperations<'_> {
    fn map_options(&self, request: OptionsRequest<'_>) -> Result<Params, Box<RawException>> {
        let (params, config, model, provider) = optional_params(request);
        if config == SelectedConfig::Watsonx {
            return watsonx::map_options(
                self.environment,
                self.client.clone(),
                params,
                model,
                provider,
            );
        }
        match family_choice(config, provider) {
            FamilyChoice::Family(kind) => map_with(&self.family(kind), params, model, provider),
            FamilyChoice::HostedVllm => map_hosted(&self.hosted(), params, model, provider),
            FamilyChoice::Nvidia => match select_rerank_config(model) {
                NvidiaNimRerankSelection::Retrieval(selected) => {
                    map_with(&selected, params, model, provider)
                }
                NvidiaNimRerankSelection::Ranking(selected) => {
                    map_with(&selected, params, model, provider)
                }
            },
            FamilyChoice::Refused(kind) => Err(Box::new(refusal(model, provider, kind))),
        }
    }

    fn send(
        &self,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> impl Future<Output = Result<RerankResponse, Box<RawException>>> + Send {
        self.send_config(request, logging)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::body::to_bytes;
    use axum::extract::Extension;
    use betterlite_config::loader::ConfigLoader;
    use betterlite_http_fixture::reply::reply;
    use betterlite_http_fixture::server::serve;
    use betterlite_server_base::auth_context::testing::master_caller;
    use rand::SeedableRng as _;
    use rand::rngs::StdRng;
    use tower::ServiceExt as _;

    use crate::api::rerank_routes::routes;
    use crate::api::rerank_routes::tests::{indices, request};
    use crate::server::chat_setup::chat_executor;
    use crate::server::shared_state::shared;
    use crate::state::ServerState;

    fn server() -> Arc<ServerState> {
        let environment =
            BTreeMap::from([(String::from("WATSONX_TOKEN"), String::from("envtoken"))]);
        let config = ConfigLoader {
            lookup: environment.clone(),
        }
        .load("model_list: []\n")
        .expect("the config loads");
        let executor =
            chat_executor(&config, &environment, StdRng::seed_from_u64(3)).expect("the executor");
        let shared_state = shared(
            Arc::clone(&executor.bundled_catalog),
            executor.client.clone(),
            environment,
        )
        .expect("the shared state");
        Arc::new(ServerState::new(
            &config,
            Arc::new(executor),
            Arc::new(shared_state),
        ))
    }

    #[tokio::test]
    async fn watsonx_route_reaches_the_rerank_upstream() {
        let answer = reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"id":"rerank-fixed","results":[{"index":1,"score":0.2,"input":{"text":"b"}},{"index":0,"score":0.9,"input":"a"}],"input_token_count":7}"#,
        );
        let serving = serve(answer, Duration::ZERO).expect("the fixture serves");
        let base = format!("http://{}", serving.address);
        let body = format!(
            r#"{{"model":"watsonx/cross-encoder/ms-marco-minilm-l-12-v2","api_base":"{base}","api_key":"sk-test","query":"q","documents":["a","b"],"top_n":1,"return_documents":true,"max_tokens_per_doc":16,"project_id":"p-1"}}"#
        );
        let response = routes(&server(), None)
            .layer(Extension(master_caller()))
            .oneshot(request("/v1/rerank", &body, Some("request-id")))
            .await
            .expect("the route answers");
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 0x0010_0000)
            .await
            .expect("the body reads");
        assert_eq!(status, 200);
        assert_eq!(indices(&bytes), vec![1, 0]);
        let sent = serving.finish().expect("the upstream request");
        assert!(
            sent.line
                .starts_with("POST /ml/v1/text/rerank?version=2024-03-13 "),
            "{}",
            sent.line
        );
        assert!(
            sent.head
                .to_lowercase()
                .contains("authorization: bearer envtoken"),
            "{}",
            sent.head
        );
    }
}
