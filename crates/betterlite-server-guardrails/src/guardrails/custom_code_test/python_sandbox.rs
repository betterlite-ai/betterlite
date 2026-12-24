#[cfg(test)]
mod tests;

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_guardrails::custom_code::runtime::{CallOutput, LoadFailure, RuntimeFailure};
use betterlite_guardrails::custom_code_execution::execution::error::SandboxError;
use betterlite_guardrails::custom_code_execution::python_host::{PythonModule, PythonModuleHost};
use betterlite_guardrails::custom_code_execution::sandbox::CompiledProgram;
use betterlite_guardrails::custom_code_execution::sandbox::globals::SandboxGlobals;
use betterlite_guardrails::primitives::http::transport::OutboundHttp;

use super::run::{SandboxHost, SandboxModule};

// The test route loads through the same host as the held guardrails, so both share one interpreter and its compiled policy
impl<T> SandboxHost for PythonModuleHost<T>
where
    T: OutboundHttp + Send + 'static,
{
    fn load(
        &self,
        program: &CompiledProgram,
        globals: &SandboxGlobals,
    ) -> Result<Box<dyn SandboxModule>, SandboxError<LoadFailure>> {
        Ok(Box::new(self.load_module(program, globals)?))
    }
}

impl SandboxModule for PythonModule {
    fn call(
        &self,
        inputs: GuardrailValue,
        request_data: GuardrailValue,
        input_type: &str,
    ) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        self.call_text(inputs, request_data, input_type)
    }
}
