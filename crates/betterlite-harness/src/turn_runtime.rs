mod approval;
pub mod control;
mod files;
mod result;
mod state;
mod step;
mod tests;

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;

use async_stream::try_stream;
use futures_core::Stream;
use futures_util::stream::BoxStream;
use tokio::time::Instant;

use crate::errors::HarnessError;
use crate::events::{Event, FileChange, RunResult};
use crate::handlers::BaseHarnessHandler;
use crate::sandbox::Sandbox;
use crate::session_runtime::AsyncSession;
use crate::session_runtime::endpoint::{SessionEndpoints, UsageCounters};
use crate::session_runtime::error::SessionRuntimeError;
use crate::snapshots::capture_text_contents;
use crate::types::{Harness, JsonObject, StopReason};

use self::approval::ApprovalTasks;
use self::control::TurnControl;
use self::files::{merge_file_changes, yielded_changes};
use self::result::{
    EndReason, OutputFailure, build_text, output_error, structured_output, usage_delta,
};
use self::state::TurnState;
use self::step::{Next, next_step};

pub(super) struct TurnStart {
    pub(super) harness: Harness,
    deadline: Option<Instant>,
    max_turns: Option<u32>,
    output_schema: Option<JsonObject>,
    session_id: String,
    before: BTreeMap<String, String>,
    before_contents: BTreeMap<String, Vec<u8>>,
    usage_before: UsageCounters,
}

impl<S, H, E> AsyncSession<S, H, E>
where
    S: Sandbox + Clone,
    H: BaseHarnessHandler,
    E: SessionEndpoints,
{
    // async-stream's ? desugaring always calls Into::into to build the stream's error item
    #[expect(
        clippy::disallowed_methods,
        reason = "try_stream!'s ? desugaring always calls Into::into to build the yielded Err; ordinary ? elsewhere still uses From::from and stays checked"
    )]
    pub fn turn_events(
        &mut self,
        prompt: String,
        control: TurnControl,
        interactive: bool,
    ) -> impl Stream<Item = Result<Event, SessionRuntimeError>> + Send + '_ {
        try_stream! {
            let _permit = self.begin_turn()?;
            self.ensure_ready().await?;
            let (start, approvals) = self.start_turn(interactive).await?;
            let mut state = TurnState::new(approvals);
            let mut propagated = None;
            let end = {
                let mut events: BoxStream<'_, Result<Event, HarnessError>> =
                    Box::pin(self.handler.turn(&mut self.ctx, &prompt));
                loop {
                    let step = next_step(&mut events, &start, &control, &mut state.approvals).await;
                    match step.into_next(&mut state, start.max_turns) {
                        Next::Event(event) => {
                            yield event;
                            state.answer_pending();
                        }
                        Next::Finish(reason) => break reason,
                        Next::Propagated(error) => {
                            propagated = Some(error);
                            break None;
                        }
                    }
                }
            };
            state.approvals.abort_all().await;
            if let Some(error) = propagated {
                Err(SessionRuntimeError::Harness(error))?;
            }
            let (yielded, result, invalid) =
                self.finish_turn(start, state, end, &control).await?;
            for change in yielded {
                yield Event::FileChange(change);
            }
            yield Event::Done { result: result.clone() };
            output_error(invalid, result)?;
        }
    }

    async fn start_turn(
        &mut self,
        interactive: bool,
    ) -> Result<(TurnStart, ApprovalTasks), SessionRuntimeError> {
        let sandbox = self.ctx.sandbox.clone();
        let before = sandbox.snapshot().await?;
        let before_contents = capture_text_contents(&sandbox, &before).await;
        let usage_before = self.usage_counters();
        self.ctx.outcome.final_text.clear();
        self.ctx.outcome.output_json = None;
        let deadline = self
            .ctx
            .settings
            .timeout
            .and_then(|timeout| Instant::now().checked_add(timeout));
        let settings = &self.ctx.settings;
        let start = TurnStart {
            harness: self.ctx.harness,
            deadline,
            max_turns: settings.max_turns,
            output_schema: settings.output_schema.clone(),
            session_id: self.ctx.session_id.clone(),
            before,
            before_contents,
            usage_before,
        };
        let approvals = ApprovalTasks::new(settings.on_approval.clone(), interactive);
        Ok((start, approvals))
    }

    async fn finish_turn(
        &mut self,
        start: TurnStart,
        mut state: TurnState,
        end: Option<EndReason>,
        control: &TurnControl,
    ) -> Result<(Vec<FileChange>, RunResult, Option<OutputFailure>), SessionRuntimeError> {
        let cancelled = control.cancelled.load(Ordering::SeqCst);
        let stop_reason = match &end {
            Some(reason) => reason.stop_reason(cancelled),
            None if cancelled => StopReason::Cancelled,
            None => StopReason::Done,
        };
        if stop_reason != StopReason::Done {
            self.interrupt().await;
        }
        let (files, yielded) = self.finish_files(&start, &mut state).await?;
        let error = end.as_ref().and_then(EndReason::error_text);
        let text = build_text(&self.ctx.outcome.final_text, &state.text_parts, error);
        let (usage, cost) = usage_delta(start.usage_before, self.usage_counters());
        let (output, invalid) = structured_output(
            start.output_schema.as_ref(),
            stop_reason,
            self.ctx.outcome.output_json.as_deref(),
            &text,
        );
        let result = RunResult {
            text,
            output,
            files,
            events: state.events.clone(),
            usage,
            cost,
            stop_reason,
            session_id: start.session_id,
        };
        self.results.push(result.clone());
        Ok((yielded, result, invalid))
    }

    async fn finish_files(
        &self,
        start: &TurnStart,
        state: &mut TurnState,
    ) -> Result<(Vec<FileChange>, Vec<FileChange>), SessionRuntimeError> {
        let files = merge_file_changes(
            &self.ctx.sandbox,
            &start.before,
            &start.before_contents,
            &state.events,
        )
        .await?;
        let yielded = yielded_changes(&files, &state.emitted_files, &mut state.events);
        Ok((files, yielded))
    }
}
