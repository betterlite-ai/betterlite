use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::SkillOperation;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::router_routing::failure::{class_failure, generic_failure};
use crate::app::inference::skill_calls::executors::{BLOBS_KEY, blank, swapped};
use crate::app::inference::skill_calls::{Blobs, SkillArgs, SkillCalls};
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::state::ServerState;

// the SDK function route_request calls when no router is involved, run on the call's own logging state
pub(super) struct SkillDirect {
    pub(super) calls: Arc<SkillCalls>,
    pub(super) state: Arc<ServerState>,
    pub(super) operation: SkillOperation,
    pub(super) base: Option<JsonValue>,
    pub(super) blobs: Blobs,
}

#[async_trait]
impl MessagesDispatch for SkillDirect {
    async fn dispatch(
        &self,
        mut data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        data.remove(BLOBS_KEY);
        if let Some(base) = &self.base {
            data.insert("api_base".to_owned(), base.clone());
        }
        let args: SkillArgs = converted(data).map_err(|class| class_failure(&class))?;
        let state = logging.ok_or_else(|| {
            class_failure(&plain_error(
                "the skill call has no logging state to run on",
            ))
        })?;
        let handle = LoggingHandle {
            state,
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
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
        // the call runs on the handle's state; nothing fails between the two swaps
        let mut own = swapped(&handle, placeholder).map_err(generic_failure)?;
        let reply = match self.operation {
            SkillOperation::Create => self.calls.create(args, &mut own, self.blobs.clone()).await,
            SkillOperation::List => self.calls.list(args, &mut own).await,
            SkillOperation::Get => self.calls.get(args, &mut own).await,
            SkillOperation::Delete => self.calls.delete(args, &mut own).await,
        };
        let _placeholder = swapped(&handle, own).map_err(generic_failure)?;
        let answer = reply.map_err(|error| class_failure(&error.class))?;
        let mut hidden = JsonMap::new();
        if let Some(base) = &self.base {
            hidden.insert("api_base".to_owned(), base.clone());
        }
        Ok(MessagesOutcome::Message {
            body: converted(&answer).map_err(|class| class_failure(&class))?,
            hidden,
        })
    }
}
