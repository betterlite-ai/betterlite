use std::sync::{Arc, PoisonError};

use betterlite_anthropic::native_compaction::anthropic::AnthropicCompaction;
use betterlite_anthropic::native_compaction::protocol::{
    CompactionProtocol, NativeCompactionProvider as _,
};
use betterlite_config::sections::router_compaction::ContextCompactionConfig;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use tokio::sync::OnceCell;

use crate::compaction_history::contracts::{SummaryRequest, Surface};
use crate::compaction_history::error::{CompactionError, ErrorKind};
use crate::router_compaction::arming::select_compactor;
use crate::router_compaction::error::RouterCompactionError;
use crate::router_compaction::parent::{Older, older, payload_model, read, with_conversation};
use crate::router_compaction::port::{CompactionCall, CompactionPort, Summarizing};
use crate::router_compaction::summary::{
    SUMMARY_PREFIX, Summary, SummaryCall, generate_summary, identity, summary_privacy,
    summary_request,
};
use crate::router_predicates::JsonMap;

// the armed call over its budget: one summary of the older history, then the request rebuilt around it
pub(super) struct Rewrite<'rewrite, 'call, Port: CompactionPort> {
    pub(super) call: &'rewrite CompactionCall<'call, Port>,
    pub(super) summarizing: &'rewrite Summarizing<'call, Port::Error>,
    pub(super) config: &'rewrite ContextCompactionConfig,
    pub(super) available: i64,
    pub(super) turn_off_message_logging: bool,
}

// the summary request sent to the picked compactor, with the parent's group for attribution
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
        let model = payload_model(payload)?;
        let input = self.room(payload, surface, model).await?;
        let protocol = match surface {
            Surface::Messages => CompactionProtocol::Messages,
            Surface::Chat | Surface::Responses => CompactionProtocol::Chat,
        };
        let summary = self
            .summary(payload, &input.request, protocol, model)
            .await?;
        let message = Json::Object(IndexMap::from([
            ("role".to_owned(), Json::Text("assistant".to_owned())),
            (
                "content".to_owned(),
                Json::Text(format!("{SUMMARY_PREFIX}{summary}")),
            ),
        ]));
        let compacted = with_conversation(
            payload,
            surface,
            &[input.instructions, &[message], input.tail],
        );
        let total = self
            .call
            .port
            .count(&compacted)
            .await
            .map_err(RouterCompactionError::Count)?;
        if total > self.available {
            return Err(RouterCompactionError::Compaction(CompactionError {
                kind: ErrorKind::Unavailable,
                model: model.to_owned(),
                reason: "The summary and retained conversation still exceed the selected deployment's budget".to_owned(),
                source: None,
            }));
        }
        Ok(compacted)
    }

    async fn room<'payload>(
        &self,
        payload: &'payload JsonMap,
        surface: Surface,
        model: &str,
    ) -> Result<Older<'payload>, RouterCompactionError<Port::Error>> {
        let input = older(
            payload,
            surface,
            self.summarizing.prefix,
            self.config.max_tokens,
        )?;
        let retained = with_conversation(payload, surface, &[input.instructions, input.tail]);
        let kept = self
            .call
            .port
            .count(&retained)
            .await
            .map_err(RouterCompactionError::Count)?;
        if kept >= self.available {
            return Err(RouterCompactionError::Compaction(CompactionError {
                kind: ErrorKind::Unavailable,
                model: model.to_owned(),
                reason:
                    "Retained instructions, tools and the latest turn leave no room for a summary"
                        .to_owned(),
                source: None,
            }));
        }
        Ok(input)
    }

    async fn summary(
        &self,
        payload: &JsonMap,
        older: &SummaryRequest,
        protocol: CompactionProtocol,
        model: &str,
    ) -> Result<String, RouterCompactionError<Port::Error>> {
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
                    return Err(RouterCompactionError::Compaction(CompactionError {
                        kind: ErrorKind::Rejected,
                        model: model.to_owned(),
                        reason: "History changed after this request's single compaction attempt"
                            .to_owned(),
                        source: None,
                    }));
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
