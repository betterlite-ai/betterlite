// verbose_logger.debug, .warning, .error and traceback.print_exc() at the iterator's own call sites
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
