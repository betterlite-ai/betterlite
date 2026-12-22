use std::sync::{Arc, PoisonError};

use betterlite_anthropic::native_compaction::anthropic::AnthropicCompaction;
use betterlite_anthropic::native_compaction::protocol::{
    CompactionProtocol, NativeCompactionProvider as _,
};
use betterlite_config::sections::router_compaction::ContextCompactionConfig;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio::sync::OnceCell;

use crate::compaction_history::blocks::field_text;
use crate::compaction_history::contracts::{SummaryRequest, Surface};
use crate::compaction_history::error::ErrorKind;
use crate::router_compaction::arming::select_compactor;
use crate::router_compaction::error::{RouterCompactionError, refusal};
use crate::router_compaction::parent::{NO_MODEL, older, read, with_conversation};
use crate::router_compaction::port::{CompactionCall, CompactionPort, Summarizing};
use crate::router_compaction::summary::{
    SUMMARY_PREFIX, Summary, SummaryCall, generate_summary, identity, summary_privacy,
    summary_request,
};
use crate::router_predicates::JsonMap;

pub(super) struct Rewrite<'rewrite, 'call, Port: CompactionPort> {
    pub(super) call: &'rewrite CompactionCall<'call, Port>,
    pub(super) summarizing: &'rewrite Summarizing<'call, Port::Error>,
    pub(super) config: &'rewrite ContextCompactionConfig,
    pub(super) available: i64,
    pub(super) turn_off_message_logging: bool,
}

struct Child {
    request: JsonMap,
    compactor: String,
    parent_model: Option<String>,
}

impl<Port: CompactionPort> Rewrite<'_, '_, Port> {
    pub(super) async fn compacted(
        &self,
        payload: &JsonMap,
        surface: Surface,
    ) -> Result<JsonMap, RouterCompactionError<Port::Error>> {
        let model = field_text(payload, "model")
            .ok_or_else(|| refusal(ErrorKind::Conversion, "", NO_MODEL))?;
        let prefix = self.summarizing.prefix;
        let input = older(payload, surface, prefix, self.config.max_tokens)?;
        let retained = with_conversation(payload, surface, &[input.instructions, input.tail]);
        if self.call.count(&retained).await? >= self.available {
            let reason =
                "Retained instructions, tools and the latest turn leave no room for a summary";
            return Err(RouterCompactionError::Compaction(refusal(
                ErrorKind::Unavailable,
                model,
                reason,
            )));
        }
        let summary = self
            .summary(payload, &input.request, surface, model)
            .await?;
        let message = Json::Object(IndexMap::from([
            ("role".to_owned(), Json::Text("assistant".to_owned())),
            (
                "content".to_owned(),
                Json::Text(format!("{SUMMARY_PREFIX}{summary}")),
            ),
        ]));
        let parts = [input.instructions, &[message], input.tail];
        let compacted = with_conversation(payload, surface, &parts);
        if self.call.count(&compacted).await? > self.available {
            let reason = "The summary and retained conversation still exceed the selected deployment's budget";
            return Err(RouterCompactionError::Compaction(refusal(
                ErrorKind::Unavailable,
                model,
                reason,
            )));
        }
        Ok(compacted)
    }

    async fn summary(
        &self,
        payload: &JsonMap,
        older: &SummaryRequest,
        surface: Surface,
        model: &str,
    ) -> Result<String, RouterCompactionError<Port::Error>> {
        let protocol = match surface {
            Surface::Messages => CompactionProtocol::Messages,
            Surface::Chat | Surface::Responses => CompactionProtocol::Chat,
        };
        let request = summary_request(
            older,
            payload,
            protocol,
            self.config.timeout_seconds,
            self.summarizing.executor.is_some(),
        )?;
        let child = self.child(request, older).await?;
        let history = identity(protocol, &child.request)?;
        let (cell, logging_disabled) = self.claim(payload, history, model)?;
        let summary_call = SummaryCall {
            dispatch: self.summarizing.dispatch,
            executor: self.summarizing.executor,
            protocol,
            parent_model: child.parent_model.as_deref(),
            logging_disabled,
            timeout_seconds: self.config.timeout_seconds,
        };
        let provider = AnthropicCompaction {
            lookup: self.call.port.lookup(),
        };
        cell.get_or_init(|| async {
            generate_summary(&summary_call, &provider, &child.request, &child.compactor)
                .await
                .map_err(Arc::new)
        })
        .await
        .clone()
        .map_err(RouterCompactionError::Summary)
    }

    async fn child(
        &self,
        request: JsonMap,
        older: &SummaryRequest,
    ) -> Result<Child, RouterCompactionError<Port::Error>> {
        let port = self.call.port;
        let (names, parent_model) = {
            let held = self
                .summarizing
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            (held.candidates.clone(), held.parent_model.clone())
        };
        let selection = select_compactor(port, self.config, &names, &request, older).await?;
        let provider = AnthropicCompaction {
            lookup: port.lookup(),
        };
        let mut child = request;
        child.extend(read::<_, JsonMap>(
            &provider.request_kwargs(),
            "compaction",
        )?);
        child.insert("model".to_owned(), Json::Text(selection.model.clone()));
        Ok(Child {
            request: child,
            compactor: selection.model,
            parent_model,
        })
    }

    // one compaction per request: a second attempt reuses the first summary only for the same history
    fn claim(
        &self,
        payload: &JsonMap,
        history: String,
        model: &str,
    ) -> Result<(Summary<Port::Error>, bool), RouterCompactionError<Port::Error>> {
        let mut held = self
            .summarizing
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match &held.summary {
            Some((existing, cell)) => {
                if *existing != history {
                    let reason = "History changed after this request's single compaction attempt";
                    return Err(RouterCompactionError::Compaction(refusal(
                        ErrorKind::Rejected,
                        model,
                        reason,
                    )));
                }
                Ok((Arc::clone(cell), self.call.privacy.message_logging_disabled))
            }
            None => {
                let private =
                    summary_privacy(payload, self.call.privacy, self.turn_off_message_logging)?;
                let cell = Arc::new(OnceCell::new());
                held.summary = Some((history, Arc::clone(&cell)));
                Ok((cell, private))
            }
        }
    }
}
