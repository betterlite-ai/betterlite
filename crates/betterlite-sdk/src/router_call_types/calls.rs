use super::CallRoute::{
    Assistants, Container, Dispatch, Generic, Interactions, ManagedAgents, Moderation, NoRoute,
    Passthrough, ResponsesById, ResponsesStream, Search, SyncGeneric, SyncManagedAgent,
    SyncVectorStore, SyncVectorStoreFile, VectorStore, VectorStoreFile,
};
use super::{CallRoute, RouterCallType, RouterCallTypes, route_for};
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::{FailureCause, GenericError};
use betterlite_core::api::response_id_codecs::response::get_model_id_from_response_id;
use betterlite_models::decisions::Json;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use std::sync::Arc;

use super::ports::Answer;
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
            .filter(|given| *given != Json::Null);
        self.call_with(kind, args, provider, client).await
    }

    pub async fn call_with(
        self: &Arc<Self>,
        kind: RouterCallType,
        args: RequestMap,
        provider: Option<String>,
        client: Option<Json>,
    ) -> Answer {
        let route = route_for(kind);
        let mut request = bind(kind, route, args, provider, client);
        let executor = || self.executors.executor(kind.as_str());
        match route {
            NoRoute => Ok(GenericOutcome::Json(Json::Null)),
            Assistants => self.assistants.assistants(request).await,
            Dispatch => self.generic.dispatch(request).await,
            Passthrough => self.generic.passthrough(request).await,
            Search => self.search.search(request, executor()?).await,
            Container => self.container.container(request, executor()?).await,
            ResponsesStream => self.responses.responses(request, executor()?).await,
            Moderation => {
                self.prepare_moderation(&mut request.args).await?;
                executor()?.call(request).await
            }
            SyncManagedAgent | ManagedAgents | SyncVectorStoreFile => {
                executor()?.call(request).await
            }
            SyncVectorStore | VectorStore
                if matches!(
                    kind,
                    RouterCallType::AvectorStoreSearch | RouterCallType::VectorStoreSearch
                ) =>
            {
                let context = self.search_context(&mut request.args)?;
                self.by_model(route, request).with_context(context).await
            }
            SyncVectorStore | VectorStore | VectorStoreFile | ResponsesById | Interactions
            | SyncGeneric | Generic => self.by_model(route, request).await,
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
        if route == ResponsesById
            && let Some(model) = get_model_id_from_response_id(text(args, "response_id")?)
        {
            args.insert(MODEL.to_owned(), Json::Text(model));
        }
        if route == Interactions {
            let model = text(args, MODEL)?;
            if let Some(agent) = text(args, "agent")?
                && Some(agent) == model
            {
                args.insert(MODEL.to_owned(), Json::Null);
            }
        }
        let optional_model = matches!(
            route,
            Interactions | SyncVectorStore | VectorStore | VectorStoreFile
        );
        if optional_model && text(args, MODEL)?.is_none() {
            return executor.call(request).await;
        }
        let blocking = matches!(route, SyncGeneric | SyncVectorStore);
        self.generic.routed(request, executor, blocking).await
    }

    fn search_context(self: &Arc<Self>, args: &mut RequestMap) -> Result<Context, GenericError> {
        args.shift_remove("_direct_vector_store_embedding_executor");
        args.shift_remove("router");
        let router = text(args, MODEL)?.is_none().then(|| Arc::clone(self));
        self.embeddings.build(args, router)
    }
}

fn bind(
    kind: RouterCallType,
    route: CallRoute,
    mut args: RequestMap,
    provider: Option<String>,
    client: Option<Json>,
) -> GenericRequest {
    let managed = matches!(route, Interactions | ManagedAgents | SyncManagedAgent);
    let files = matches!(
        kind,
        RouterCallType::AfileDelete | RouterCallType::AfileContent
    );
    let vector = matches!(
        route,
        VectorStore | SyncVectorStore | VectorStoreFile | SyncVectorStoreFile
    );
    if (managed || files || vector || matches!(route, Assistants | Container))
        && let Some(value) = provider.or_else(|| managed.then(|| String::from("gemini")))
    {
        args.entry(CUSTOM_LLM_PROVIDER.to_owned())
            .or_insert(Json::Text(value));
    }
    if matches!(
        route,
        Assistants | SyncVectorStoreFile | Generic | Passthrough
    ) && let Some(value) = client
    {
        args.insert(CLIENT.to_owned(), value);
    }
    GenericRequest {
        call_type: kind.as_str().to_owned(),
        args,
        logging: None,
        caller: None,
    }
}
