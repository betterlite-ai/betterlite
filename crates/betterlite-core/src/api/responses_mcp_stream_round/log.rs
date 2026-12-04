#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoundLevel {
    Debug,
    Warning,
    Error,
    Traceback,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoundDiagnostic {
    pub level: RoundLevel,
    pub message: String,
}

pub trait RoundLog: Send + Sync {
    fn record(&self, diagnostic: RoundDiagnostic);
}

// A log that keeps nothing, for callers that only read the round's frames.
pub struct NoLog;

impl RoundLog for NoLog {
    fn record(&self, _diagnostic: RoundDiagnostic) {}
}
