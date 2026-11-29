use std::sync::Arc;

use betterlite_logging::verbose_hooks::{ConsoleSink, LoggerSink, VerboseHooks};
use betterlite_redact::error::RedactionError;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_redact::structured::Payload;
use rust_decimal::Decimal;

use crate::stream_usage_assembly::wire::Usage as WireUsage;
use crate::streamed_response_assembly::cost::{CostError, CostInput, StreamCostCalculator};

// No logging object reaches the collected builder, so LiteLLM's logging cost calculator answers nothing.
pub struct NoCosts;

impl StreamCostCalculator for NoCosts {
    fn completion_cost(
        &self,
        _input: &CostInput<'_>,
        _provider: Option<&str>,
    ) -> Result<Option<Decimal>, CostError> {
        Ok(None)
    }

    // Decimal::default() is the same zero pair, so a mutant of this body answers the same value
    #[cfg_attr(test, mutants::skip)]
    fn prompt_completion_cost(
        &self,
        _model: &str,
        _usage: &WireUsage,
    ) -> Result<(Decimal, Decimal), CostError> {
        Ok((Decimal::ZERO, Decimal::ZERO))
    }
}

pub struct SilentLogger;

impl LoggerSink for SilentLogger {
    fn debug(&self, _payload: &Payload) -> bool {
        true
    }

    fn info(&self, _payload: &Payload) -> bool {
        true
    }

    fn error(&self, _payload: &Payload) -> bool {
        true
    }

    fn debug_enabled(&self) -> bool {
        false
    }
}

pub struct SilentConsole;

impl ConsoleSink for SilentConsole {
    fn print(&self, _payload: &Payload) -> bool {
        true
    }
}

pub fn silent_hooks() -> Result<VerboseHooks<SilentLogger, SilentConsole>, RedactionError> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)?;
    Ok(VerboseHooks {
        logger: SilentLogger,
        console: SilentConsole,
        set_verbose: Payload::Bool(false),
        redactor: Arc::new(redactor),
    })
}
