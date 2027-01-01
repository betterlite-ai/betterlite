use std::sync::Arc;

use super::RouterCallTypes;
use crate::call_setup::RequestMap;
use crate::router_call_contract::error::GenericError;
use crate::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use crate::router_completion::types::{Deployment, Picked};
use crate::router_generic::RouterGeneric;
use crate::router_passthrough::route_passthrough_call;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use opentelemetry::Context;

pub type Answer = Result<GenericOutcome, GenericError>;
pub type Executor = Arc<dyn GenericCallExecutor>;

#[async_trait]
pub trait Engine: Send + Sync {
    async fn dispatch(&self, request: GenericRequest) -> Answer;
    async fn passthrough(&self, request: GenericRequest) -> Answer;
    async fn routed(&self, request: GenericRequest, executor: Executor, blocking: bool) -> Answer;
}

#[async_trait]
impl Engine for RouterGeneric {
    async fn dispatch(&self, request: GenericRequest) -> Answer {
        self.generic_call(request).await
    }
    async fn passthrough(&self, request: GenericRequest) -> Answer {
        Ok(GenericOutcome::Http(
            route_passthrough_call(self, request).await?,
        ))
    }
    async fn routed(&self, request: GenericRequest, executor: Executor, blocking: bool) -> Answer {
        if blocking {
            self.generic_call_blocking(&request.call_type, executor, request.args)
                .await
        } else {
            self.generic_call_with_fallbacks(executor, None, request)
                .await
        }
    }
}

#[async_trait]
pub trait Assistants: Send + Sync {
    async fn assistants(&self, request: GenericRequest) -> Answer;
}
#[async_trait]
pub trait Search: Send + Sync {
    async fn search(&self, request: GenericRequest, executor: Executor) -> Answer;
}
#[async_trait]
pub trait Responses: Send + Sync {
    async fn responses(&self, request: GenericRequest, executor: Executor) -> Answer;
}
#[async_trait]
pub trait Container: Send + Sync {
    async fn container(&self, request: GenericRequest, executor: Executor) -> Answer;
}
#[async_trait]
pub trait Moderation: Send + Sync {
    fn before(&self, model: &str, request: &mut RequestMap) -> Result<(), GenericError>;
    fn known(&self, model: &str) -> Result<bool, GenericError>;
    async fn select(&self, model: &str, request: &RequestMap) -> Result<Deployment, GenericError>;
    async fn select_for_caller(
        &self,
        model: &str,
        request: &RequestMap,
        _caller: Option<&UserAPIKeyAuth>,
    ) -> Result<Picked, GenericError> {
        Ok(Picked {
            deployment: self.select(model, request).await?,
            edits: RequestMap::new(),
            removed: Vec::new(),
        })
    }
    fn update(&self, deployment: &Deployment, request: &mut RequestMap)
    -> Result<(), GenericError>;
}

pub trait EmbeddingFactory: Send + Sync {
    fn build(
        &self,
        request: &RequestMap,
        router: Option<Arc<RouterCallTypes>>,
    ) -> Result<Context, GenericError>;
}
