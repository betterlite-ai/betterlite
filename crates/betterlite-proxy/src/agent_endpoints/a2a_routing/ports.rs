use std::error::Error;
use std::future::Future;

use betterlite_a2a::version_convert::JsonObject;
use betterlite_core::agents::AgentResponse;

use super::RoutingAuth;

// B124's registry read-through, which finds an agent by id or by name
pub trait AgentLookup: Sync {
    type Failure: Error + Send + Sync + 'static;

    fn get(
        &self,
        id_or_name: &str,
    ) -> impl Future<Output = Result<Option<AgentResponse>, Self::Failure>> + Send;
}

// B4780's is_agent_allowed over the caller's key
pub trait InvocationGate: Sync {
    type Key: Send + Sync;

    fn is_allowed(
        &self,
        agent_id: &str,
        auth: Option<&RoutingAuth<Self::Key>>,
    ) -> impl Future<Output = bool> + Send;
}

// litellm.<route_type>(**data); route_type is a method name such as acompletion or aresponses
pub trait CompletionBridge: Sync {
    type Output: Send;

    fn call(&self, route_type: &str, data: JsonObject)
    -> impl Future<Output = Self::Output> + Send;
}
