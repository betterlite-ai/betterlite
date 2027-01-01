use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::call_wrapper::metadata::{MetadataUpdate, update_answer};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock as _};
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_ops::policy_catalog_routes::sdk::ports::Runtime;

use super::{SkillMetadata, SkillOperation};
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
    pub(super) logging: Arc<Mutex<LoggingState>>,
    pub(super) metadata: SkillMetadata,
}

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

    async fn logged(
        &self,
        runtime: &Runtime,
        handle: &LoggingHandle,
        args: SkillArgs,
        blobs: Blobs,
    ) -> Result<SkillResult, MessagesCallError> {
        let call_id = args
            .get("litellm_call_id")
            .and_then(Json::optional_str)
            .map(str::to_owned);
        let call_type = <&'static str>::from(self.operation.route_type());
        let placeholder = blank(runtime, &self.state.redactor, call_type, call_id.as_deref())
            .map_err(generic_failure)?;
        let mut own = swapped(handle, placeholder).map_err(generic_failure)?;
        let reply = self.run(args, blobs, &mut own).await;
        let _placeholder = swapped(handle, own).map_err(generic_failure)?;
        Ok(reply)
    }
}

#[async_trait]
impl MessagesDispatch for SkillDirect {
    async fn dispatch(
        &self,
        data: JsonMap,
        logging: Option<Arc<Mutex<LoggingState>>>,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let metadata = self.metadata.as_ref().map_err(|error| {
            generic_failure(GenericError::from(plain_error(&error.to_string())))
        })?;
        let (args, blobs) = self.arguments(data)?;
        let runtime = Runtime {
            start: Instant::now(),
        };
        // an agent route dispatches without a logging state, so the request's own serves
        let handle = LoggingHandle {
            state: logging.unwrap_or_else(|| Arc::clone(&self.logging)),
            correlation: Arc::default(),
            deferred: Arc::default(),
        };
        let start = runtime.now();
        let reply = self.logged(&runtime, &handle, args.clone(), blobs).await?;
        let mut answer = reply.map_err(provider_failure)?;
        let update = MetadataUpdate {
            logging: Some(&handle),
            call_type: <&'static str>::from(self.operation.route_type()),
            model: args.get("model").and_then(Json::optional_str),
            request: &args,
            times: CallTimes {
                start,
                end: runtime.now(),
            },
            answer: None,
        };
        update_answer(metadata.as_ref(), &mut answer, update).await;
        Ok(MessagesOutcome::Message {
            body: converted(&answer).map_err(|class| class_failure(&class))?,
            hidden: JsonMap::new(),
        })
    }
}
