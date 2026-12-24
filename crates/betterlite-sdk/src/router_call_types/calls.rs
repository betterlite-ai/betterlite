use super::{CallRoute, RouterCallType, RouterCallTypes, route_for};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};
use betterlite_core::api::response_id_codecs::response::get_model_id_from_response_id;
use betterlite_models::decisions::Json;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use std::sync::Arc;

use super::ports::{Answer, VectorContext};
use crate::router_call_contract::{GenericOutcome, GenericRequest};
use crate::router_generic::{CUSTOM_LLM_PROVIDER, MODEL};
use crate::router_single_calls::CLIENT;

fn text<'args>(args: &'args RequestMap, key: &str) -> Result<Option<&'args str>, GenericError> {
    match args.get(key) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(value)) => Ok(Some(value)),
        Some(Json::Number(_) | Json::Object(_) | Json::List(_) | Json::Bool(_)) => {
            Err(GenericError::from(FailureCause::Argument {
                key: key.to_owned(),
                expected: "a string",
            }))
        }
    }
}

impl RouterCallTypes {
    pub async fn call(self: &Arc<Self>, name: &str, mut args: RequestMap) -> Answer {
        let kind = RouterCallType::from_name(name)?;
        let provider = text(&args, CUSTOM_LLM_PROVIDER)?.map(str::to_owned);
        args.shift_remove(CUSTOM_LLM_PROVIDER);
        let client = args
            .shift_remove(CLIENT)
            .filter(|value| *value != Json::Null);
        self.call_with(kind, args, provider, client).await
    }

    pub async fn call_with(
        self: &Arc<Self>,
        kind: RouterCallType,
        mut args: RequestMap,
        provider: Option<String>,
        client: Option<Json>,
    ) -> Answer {
        let route = route_for(kind);
        bind(kind, route, &mut args, provider, client);
        let name = kind.as_str();
        let request = GenericRequest {
            call_type: name.to_owned(),
            args,
        };
        self.execute(kind, request).await
    }

    async fn execute(
        self: &Arc<Self>,
        kind: RouterCallType,
        mut request: GenericRequest,
    ) -> Answer {
        let name = kind.as_str();
        let route = route_for(kind);
        match route {
            CallRoute::NoRoute => Ok(GenericOutcome::Json(Json::Null)),
            CallRoute::Assistants => self.assistants.assistants(request).await,
            CallRoute::Dispatch => self.generic.dispatch(request).await,
            CallRoute::Passthrough => self.generic.passthrough(request).await,
            CallRoute::Search => {
                self.search
                    .search(request, self.executors.executor(name)?)
                    .await
            }
            CallRoute::Container => {
                self.container
                    .container(request, self.executors.executor(name)?)
                    .await
            }
            CallRoute::ResponsesStream => {
                self.responses
                    .responses(request, self.executors.executor(name)?)
                    .await
            }
            CallRoute::Moderation => {
                self.prepare_moderation(&mut request.args).await?;
                self.executors.executor(name)?.call(request).await
            }
            CallRoute::SyncManagedAgent
            | CallRoute::ManagedAgents
            | CallRoute::SyncVectorStoreFile => self.executors.executor(name)?.call(request).await,
            CallRoute::SyncVectorStore | CallRoute::VectorStore | CallRoute::VectorStoreFile => {
                self.vector(kind, request).await
            }
            CallRoute::ResponsesById
            | CallRoute::Interactions
            | CallRoute::SyncGeneric
            | CallRoute::Generic => self.by_model(route, request).await,
        }
    }

    async fn prepare_moderation(&self, args: &mut RequestMap) -> Result<(), GenericError> {
        let initial = text(args, MODEL)?.unwrap_or_default().to_owned();
        self.moderation.before(&initial, args)?;
        if let Some(model) = text(args, MODEL)?
            && self.moderation.known(model)?
        {
            let deployment = self.moderation.select(model, args).await?;
            let target =
                text(&deployment.litellm_params, MODEL)?.ok_or_else(|| FailureCause::Argument {
                    key: "litellm_params.model".to_owned(),
                    expected: "a string",
                })?;
            args.insert(MODEL.to_owned(), Json::Text(target.to_owned()));
            self.moderation.update(&deployment, args)?;
            args.extend(deployment.litellm_params);
        }
        Ok(())
    }

    async fn by_model(&self, route: CallRoute, mut request: GenericRequest) -> Answer {
        let executor = self.executors.executor(&request.call_type)?;
        let args = &mut request.args;
        if route == CallRoute::ResponsesById
            && let Some(model) = get_model_id_from_response_id(text(args, "response_id")?)
        {
            args.insert(MODEL.to_owned(), Json::Text(model));
        }
        if route == CallRoute::Interactions {
            let model = text(args, MODEL)?;
            if let Some(agent) = text(args, "agent")?
                && Some(agent) == model
            {
                args.insert(MODEL.to_owned(), Json::Null);
            }
            if text(args, MODEL)?.is_none() {
                return executor.call(request).await;
            }
        }
        self.generic
            .routed(request, executor, route == CallRoute::SyncGeneric)
            .await
    }

    async fn vector(self: &Arc<Self>, kind: RouterCallType, mut request: GenericRequest) -> Answer {
        let executor = self.executors.executor(&request.call_type)?;
        let routed = text(&request.args, MODEL)?.is_some();
        let blocking = route_for(kind) == CallRoute::SyncVectorStore;
        let context = if matches!(
            kind,
            RouterCallType::AvectorStoreSearch | RouterCallType::VectorStoreSearch
        ) {
            request
                .args
                .shift_remove("_direct_vector_store_embedding_executor");
            request.args.shift_remove("router");
            let embedding = self.embeddings.build(&request.args)?;
            // The JSON argument map cannot carry Rust handles. Scope them to this call, including fallback attempts.
            Context::current_with_value(VectorContext {
                embedding,
                router: (!routed).then(|| Arc::clone(self)),
            })
        } else {
            Context::current()
        };
        async {
            if routed {
                self.generic.routed(request, executor, blocking).await
            } else {
                executor.call(request).await
            }
        }
        .with_context(context)
        .await
    }
}

fn bind(
    kind: RouterCallType,
    route: CallRoute,
    args: &mut RequestMap,
    provider: Option<String>,
    client: Option<Json>,
) {
    let managed = matches!(
        route,
        CallRoute::Interactions | CallRoute::ManagedAgents | CallRoute::SyncManagedAgent
    );
    let files = matches!(
        kind,
        RouterCallType::AfileDelete | RouterCallType::AfileContent
    );
    if managed
        || files
        || matches!(
            route,
            CallRoute::Assistants
                | CallRoute::VectorStore
                | CallRoute::SyncVectorStore
                | CallRoute::VectorStoreFile
                | CallRoute::SyncVectorStoreFile
                | CallRoute::Container
        )
    {
        let supplied = provider.or_else(|| managed.then(|| String::from("gemini")));
        if let Some(value) = supplied {
            args.entry(CUSTOM_LLM_PROVIDER.to_owned())
                .or_insert(Json::Text(value));
        }
    }
    if matches!(
        route,
        CallRoute::Assistants
            | CallRoute::SyncVectorStoreFile
            | CallRoute::Generic
            | CallRoute::Passthrough
    ) && let Some(value) = client
    {
        args.insert(CLIENT.to_owned(), value);
    }
}
