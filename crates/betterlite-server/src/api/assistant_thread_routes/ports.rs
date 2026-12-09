use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_openai::threads::records::{ThreadMessage, ThreadMessagePage, ThreadRecord};

use crate::api::assistant_dispatch::operation::AssistantOperation;
use crate::api::request_intake::IntakeCaller;

use super::error::CallFailure;

// One call of one thread or message handler: the decorated data dict and the path id, if the route has one.
pub(crate) struct ThreadCall {
    pub(crate) operation: AssistantOperation,
    pub(crate) data: BTreeMap<String, Json>,
    pub(crate) thread_id: Option<String>,
}

// The records the four handled wrappers answer with, after the dispatcher's other outcomes are ruled out.
pub(crate) enum ThreadOutcome {
    Thread(Option<ThreadRecord>),
    Message(Box<ThreadMessage>),
    Messages(Box<ThreadMessagePage>),
}

// A success: the record a client receives and the hidden params its response headers report.
pub(crate) struct ThreadReply {
    pub(crate) outcome: ThreadOutcome,
    pub(crate) hidden: JsonMap,
}

#[async_trait]
pub(crate) trait ThreadCalls: Send + Sync {
    async fn call(&self, call: ThreadCall) -> Result<ThreadReply, CallFailure>;
}

// The request data the failure hook sees, next to the message the handler caught.
pub(crate) struct FailureCall<'call> {
    pub(crate) message: &'call str,
    pub(crate) data: &'call JsonMap,
}

// An HTTPException a hook raises; the first one becomes the answer.
pub(crate) struct HttpFailure {
    pub(crate) status: u16,
    pub(crate) message: String,
}

#[async_trait]
pub(crate) trait ThreadHooks: Send + Sync {
    async fn failure(&self, call: FailureCall<'_>) -> Option<HttpFailure>;

    fn success(&self, call_id: &str);
}

// B8395's ProxyLogging is not reachable from ServerState yet, so production runs the hook-free path.
pub(crate) struct PassThroughHooks;

#[async_trait]
impl ThreadHooks for PassThroughHooks {
    async fn failure(&self, _call: FailureCall<'_>) -> Option<HttpFailure> {
        None
    }

    fn success(&self, _call_id: &str) {}
}

// The failure B1103's authenticated preparation returns, in the shape the route renders.
pub(crate) struct PrepareFailure {
    pub(crate) status: u16,
    pub(crate) error_type: String,
    pub(crate) param: Option<String>,
    pub(crate) message: String,
}

// B1103's preparation seam: the decorated data dict, or the failure its intake returned.
pub(crate) trait ThreadPrepare: Send + Sync {
    fn decorate(
        &self,
        caller: &IntakeCaller,
        body: &[u8],
    ) -> Result<BTreeMap<String, Json>, PrepareFailure>;
}
