use crate::complexity_evaluation::error::EvaluationError;

// the pinned evaluator fails below 80 percent and warns below 90 percent of the corpus
const PERCENT_SCALE: usize = 100;
const FAILED_BELOW_PERCENT: usize = 80;
const WARNING_BELOW_PERCENT: usize = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    Failed,
    Warning,
    Passed,
}

impl RunOutcome {
    pub fn for_report(passed: usize, total: usize) -> Result<Self, EvaluationError> {
        if total == 0 {
            return Err(EvaluationError::EmptyCorpus);
        }
        let scaled = passed
            .checked_mul(PERCENT_SCALE)
            .ok_or(EvaluationError::Overflow)?;
        let failed_below = total
            .checked_mul(FAILED_BELOW_PERCENT)
            .ok_or(EvaluationError::Overflow)?;
        if scaled < failed_below {
            return Ok(Self::Failed);
        }
        let warning_below = total
            .checked_mul(WARNING_BELOW_PERCENT)
            .ok_or(EvaluationError::Overflow)?;
        if scaled < warning_below {
            return Ok(Self::Warning);
        }
        Ok(Self::Passed)
    }

    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::Failed => 1,
            Self::Warning | Self::Passed => 0,
        }
    }
}
