use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericRequest};
use betterlite_sdk::router_call_types::RouterCallTypes;
use betterlite_sdk::router_call_types::ports::{Answer, Executor};

use super::{CallerEngine, StoreContext};

struct StoreExecutor {
    inner: Executor,
    context: StoreContext,
}

#[async_trait]
impl GenericCallExecutor for StoreExecutor {
    async fn call(&self, mut request: GenericRequest) -> Answer {
        request.caller = Some(Arc::clone(&self.context.caller));
        request.logging = Some(self.context.logging.clone());
        self.inner.call(request).await
    }
}

impl StoreContext {
    // The table binds fresh requests. Model-less calls bypass its engine and enter the executor directly.
    pub(super) async fn call(
        self,
        table: &RouterCallTypes,
        name: &str,
        args: RequestMap,
    ) -> Answer {
        let engine = CallerEngine {
            inner: Arc::clone(&table.generic),
            caller: Arc::clone(&self.caller),
            logging: Some(self.logging.clone()),
        };
        let executor = StoreExecutor {
            inner: table.executors.executor(name)?,
            context: self,
        };
        let executors = GenericExecutors::new(vec![(name.to_owned(), Arc::new(executor))])
            .map_err(|error| plain_error(&error.to_string()))?;
        let scoped = Arc::new(RouterCallTypes {
            generic: Arc::new(engine),
            executors,
            assistants: Arc::clone(&table.assistants),
            moderation: Arc::clone(&table.moderation),
            responses: Arc::clone(&table.responses),
            search: Arc::clone(&table.search),
            container: Arc::clone(&table.container),
            embeddings: Arc::clone(&table.embeddings),
        });
        Box::pin(scoped.call(name, args)).await
    }
}
