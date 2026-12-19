use std::collections::BTreeSet;

use crate::events::{Approval, Event};

use super::approval::ApprovalTasks;
use super::files::kind_name;
use super::result::EndReason;

pub(super) struct TurnState {
    pub(super) events: Vec<Event>,
    pub(super) text_parts: String,
    pub(super) emitted_files: BTreeSet<(String, &'static str)>,
    pub(super) approvals: ApprovalTasks,
    pending: Option<Approval>,
    tool_calls: u32,
}

pub(super) enum Flow {
    Yield(Event),
    Stop(EndReason),
}

impl TurnState {
    pub(super) const fn new(approvals: ApprovalTasks) -> Self {
        Self {
            events: Vec::new(),
            text_parts: String::new(),
            emitted_files: BTreeSet::new(),
            approvals,
            pending: None,
            tool_calls: 0,
        }
    }

    pub(super) fn record(&mut self, event: Event, max_turns: Option<u32>) -> Flow {
        match &event {
            Event::ToolCall { .. } => {
                self.tool_calls = self.tool_calls.saturating_add(1);
                if max_turns.is_some_and(|limit| self.tool_calls > limit) {
                    return Flow::Stop(EndReason::MaxTurns);
                }
            }
            Event::Text { delta } => self.text_parts.push_str(delta),
            Event::FileChange(change) => {
                self.emitted_files
                    .insert((change.path.clone(), kind_name(change.kind)));
            }
            Event::Approval(approval) => {
                self.approvals.route(approval.clone());
                self.pending = Some(approval.clone());
            }
            Event::Reasoning { .. }
            | Event::ToolResult { .. }
            | Event::Compaction { .. }
            | Event::Done { .. } => {}
        }
        self.events.push(event.clone());
        Flow::Yield(event)
    }

    pub(super) fn answer_pending(&mut self) {
        if let Some(approval) = self.pending.take() {
            self.approvals.answer_unanswered(&approval);
        }
    }
}
