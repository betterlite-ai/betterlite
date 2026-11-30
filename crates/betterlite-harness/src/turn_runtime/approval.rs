use std::collections::HashMap;
use std::sync::Arc;

use tokio::task::{Id, JoinError, JoinSet};

use crate::context::ApprovalHandler;
use crate::events::{Approval, Decision};

pub(super) struct ApprovalTasks {
    pub(super) tasks: JoinSet<bool>,
    approvals: HashMap<Id, Approval>,
    callback: Option<ApprovalHandler>,
    interactive: bool,
}

impl ApprovalTasks {
    pub(super) fn new(callback: Option<ApprovalHandler>, interactive: bool) -> Self {
        Self {
            tasks: JoinSet::new(),
            approvals: HashMap::new(),
            callback,
            interactive,
        }
    }

    pub(super) fn route(&mut self, approval: Approval) {
        if let Some(callback) = &self.callback {
            let callback = Arc::clone(callback);
            let pending = approval.clone();
            let handle = self.tasks.spawn(async move { (callback)(pending).await });
            self.approvals.insert(handle.id(), approval);
            return;
        }
        if !self.interactive {
            let decision = Decision::Deny {
                reason: "no approval handler".to_owned(),
            };
            resolve(&approval, decision);
        }
    }

    pub(super) fn settle(&mut self, joined: Result<(Id, bool), JoinError>) {
        match joined {
            Ok((id, allowed)) => {
                let Some(approval) = self.approvals.remove(&id) else {
                    return;
                };
                let decision = if allowed {
                    Decision::Allow
                } else {
                    Decision::Deny {
                        reason: "denied by on_approval".to_owned(),
                    }
                };
                resolve(&approval, decision);
            }
            Err(error) => {
                let Some(approval) = self.approvals.remove(&error.id()) else {
                    return;
                };
                tracing::warn!(
                    tool = %approval.tool,
                    error = %error,
                    "harness: on_approval raised; denying the tool"
                );
                let decision = Decision::Deny {
                    reason: format!("on_approval raised: {error}"),
                };
                resolve(&approval, decision);
            }
        }
    }

    pub(super) fn answer_unanswered(&self, approval: &Approval) {
        if self.callback.is_some() {
            return;
        }
        if approval.decision.initialized() {
            return;
        }
        let decision = Decision::Deny {
            reason: "approval not answered".to_owned(),
        };
        resolve(approval, decision);
    }

    pub(super) async fn abort_all(&mut self) {
        self.tasks.abort_all();
        while self.tasks.join_next().await.is_some() {}
    }
}

fn resolve(approval: &Approval, decision: Decision) {
    if approval.decision.set(decision).is_err() {
        tracing::debug!(tool = %approval.tool, "harness: the approval was already answered");
    }
}
