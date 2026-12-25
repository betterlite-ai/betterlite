use std::str;

use crate::capability_forecast::reply::{SCAN_BUDGET, ScanError, parse_object};

use super::error::TwoSolverError;
use super::verdict::Verdict;

pub const MAX_SOLVER_REPLY_BYTES: usize = 0x0010_0000;

pub fn parse_solver_reply(reply: &[u8]) -> Result<Verdict, TwoSolverError> {
    if reply.len() > MAX_SOLVER_REPLY_BYTES {
        return Err(TwoSolverError::ReplyTooLarge {
            bytes: reply.len(),
            limit: MAX_SOLVER_REPLY_BYTES,
        });
    }
    let content =
        str::from_utf8(reply).map_err(|source| TwoSolverError::ReplyNotText { source })?;
    let verdict: Verdict = parse_object(content, SCAN_BUDGET)?;
    verdict.validate()
}

impl From<ScanError> for TwoSolverError {
    fn from(error: ScanError) -> Self {
        match error {
            ScanError::NoVerdictObject => Self::NoVerdictObject,
            ScanError::VerdictSchema(source) => Self::VerdictSchema { source },
        }
    }
}
