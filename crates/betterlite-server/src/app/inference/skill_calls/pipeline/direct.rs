use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::SkillOperation;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_calls::upload_handoff::executors::Uploads;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::skill_calls::error::SkillCallError;
use crate::app::inference::skill_calls::executors::{BLOBS_KEY, blank, swapped};
use crate::app::inference::skill_calls::{Blobs, SkillArgs, SkillCalls, SkillResult};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::state::ServerState;

pub(super) struct SkillDirect {
    pub(super) calls: Arc<SkillCalls>,
    pub(super) state: Arc<ServerState>,
    pub(super) operation: SkillOperation,
    pub(super) base: Option<JsonValue>,
    pub(super) uploads: Arc<Uploads>,
}

// the class's failure, with the provider's own response headers when it answered with some
fn provider_failure(error: SkillCallError) -> MessagesCallError {
    match class_failure(&error.class) {
        MessagesCallError::Call(mut call) if !error.headers.is_empty() => {
            call.provider_headers = Some(Box::new(error.headers.into_iter().collect()));
            MessagesCallError::Call(call)
        }
        other => other,
    }
}

impl SkillDirect {
    // the SDK arguments: the route's base fills in only when the pre-call step wrote none, and a create's files come out of the handoff
    fn arguments(&self, mut data: JsonMap) -> Result<(SkillArgs, Blobs), MessagesCallError> {
        let blobs = if let Some(JsonValue::String(key)) = data.remove(BLOBS_KEY) {
            Blobs::clone(&self.uploads.skills.get(&key).map_err(generic_failure)?)
        } else {
            Blobs::new()
        };
        if let Some(base) = &self.base {
            data.entry("api_base".to_owned())
                .or_insert_with(|| base.clone());
        }
        let args = converted(data).map_err(|class| class_failure(&class))?;
        Ok((args, blobs))
    }

    async fn run(&self, args: SkillArgs, blobs: Blobs, log: &mut LoggingState) -> SkillResult {
        match self.operation {
            SkillOperation::Create => self.calls.create(args, log, blobs).await,
            SkillOperation::List => self.calls.list(args, log).await,
            SkillOperation::Get => self.calls.get(args, log).await,
            SkillOperation::Delete => self.calls.delete(args, log).await,
        }
    }
}

#[async_trait]
impl MessagesDispatch for SkillDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let (args, blobs) = self.arguments(data)?;
        let runtime = Runtime {
            start: Instant::now(),
        };
        let call_id = args
            .get("litellm_call_id")
            .and_then(Json::optional_str)
            .map(str::to_owned);
        let call_type = <&'static str>::from(self.operation.route_type());
        let placeholder = blank(
            &runtime,
            &self.state.redactor,
            call_type,
            call_id.as_deref(),
        )
        .map_err(generic_failure)?;
        // an agent route calls without the request's logging state, so the call keeps a state of its own
        let handle = logging.map(|state| LoggingHandle {
            state,
            correlation: Arc::default(),
            deferred: Arc::default(),
        });
        let mut own = match &handle {
            Some(shared) => swapped(shared, placeholder).map_err(generic_failure)?,
            None => placeholder,
        };
        let reply = self.run(args, blobs, &mut own).await;
        if let Some(shared) = &handle {
            let _placeholder = swapped(shared, own).map_err(generic_failure)?;
        }
        let answer = reply.map_err(provider_failure)?;
        Ok(MessagesOutcome::Message {
            body: converted(&answer).map_err(|class| class_failure(&class))?,
            hidden: JsonMap::new(),
        })
    }
}
