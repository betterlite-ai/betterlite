mod call;
mod coroutine;
mod error;
mod globals;
mod guards;
mod policy;
mod primitives;
mod runtime;
pub mod source;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_pyhost::optional_library::OptionalLibrary;
use pyo3::types::{PyAnyMethods as _, PyCFunction, PyDict, PyDictMethods as _, PyTuple};
use pyo3::{Bound, Py, PyAny, PyResult, Python};

use crate::custom_code::runtime::{
    CallArguments, CallOutput, LoadFailure, LoadedModule, ModuleHost, RuntimeFailure,
    input_type_name,
};
use crate::custom_code_execution::execution::error::SandboxError;
use crate::custom_code_execution::sandbox::CompiledProgram;
use crate::custom_code_execution::sandbox::globals::SandboxGlobals;
use crate::primitives::call::Primitives;
use crate::primitives::http::transport::OutboundHttp;

use call::{Invocation, invoke};
use error::{Raised, as_load_error, checked, guard_operation};
use globals::build_globals;
use primitives::{PrimitiveCaller, PrimitivesCaller};
use runtime::{Runtime, build_runtime};
use source::InterpreterSource;

pub struct PythonModuleHost<T: OutboundHttp> {
    source: Arc<dyn InterpreterSource>,
    primitives: Arc<Primitives<T>>,
    library: OptionalLibrary,
    runtime: Mutex<Option<Arc<Runtime>>>,
}

pub struct PythonModule {
    runtime: Arc<Runtime>,
    apply_guardrail: Py<PyAny>,
}

enum LoadStage {
    Missing,
    NotCallable,
    Ready(Py<PyAny>),
}

impl<T> PythonModuleHost<T>
where
    T: OutboundHttp + Send + 'static,
{
    #[must_use]
    pub fn new<S>(source: S, primitives: Arc<Primitives<T>>) -> Self
    where
        S: InterpreterSource + 'static,
    {
        Self {
            source: Arc::new(source),
            primitives,
            library: OptionalLibrary::default(),
            runtime: Mutex::new(None),
        }
    }

    pub fn load_module(
        &self,
        program: &CompiledProgram,
        globals: &SandboxGlobals,
    ) -> Result<PythonModule, SandboxError<LoadFailure>> {
        let runtime = self.runtime()?;
        let stage =
            guard_operation(|| load_stage(&runtime, program, globals)).map_err(as_load_error)?;
        match stage {
            LoadStage::Missing => Err(SandboxError::Failed(LoadFailure::MissingFunction)),
            LoadStage::NotCallable => Err(SandboxError::Failed(LoadFailure::NotCallable)),
            LoadStage::Ready(apply_guardrail) => Ok(PythonModule {
                runtime,
                apply_guardrail,
            }),
        }
    }

    fn runtime(&self) -> Result<Arc<Runtime>, SandboxError<LoadFailure>> {
        {
            let stored = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(runtime) = stored.as_ref() {
                return Ok(Arc::clone(runtime));
            }
        }
        let primitive_caller: Arc<dyn PrimitiveCaller> = Arc::new(PrimitivesCaller {
            primitives: Arc::clone(&self.primitives),
        });
        let built = Arc::new(
            guard_operation(|| {
                build_runtime(self.source.as_ref(), &self.library, primitive_caller)
            })
            .map_err(as_load_error)?,
        );
        let mut stored = self.runtime.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(runtime) = stored.as_ref() {
            return Ok(Arc::clone(runtime));
        }
        *stored = Some(Arc::clone(&built));
        drop(stored);
        Ok(built)
    }
}

impl<T> ModuleHost for PythonModuleHost<T>
where
    T: OutboundHttp + Send + 'static,
{
    fn load(
        &self,
        program: &CompiledProgram,
        globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        Ok(Box::new(self.load_module(program, globals)?))
    }
}

impl PythonModule {
    pub fn call_text(
        &self,
        inputs: GuardrailValue,
        request_data: GuardrailValue,
        input_type: &str,
    ) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        let invocation = guard_operation(|| {
            invoke(
                &self.runtime,
                &self.apply_guardrail,
                inputs,
                request_data,
                input_type,
            )
        })?;
        match invocation {
            Invocation::Value(value) => Ok(CallOutput::Value(value)),
            Invocation::Pending(pending) => Ok(CallOutput::Pending(pending)),
        }
    }
}

impl LoadedModule for PythonModule {
    fn call(&self, arguments: CallArguments) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        let CallArguments {
            inputs,
            request_data,
            input_type,
        } = arguments;
        self.call_text(inputs, request_data, input_type_name(input_type))
    }
}

fn object_closure<F>(py: Python<'_>, body: F) -> PyResult<Py<PyAny>>
where
    F: Fn(&Bound<'_, PyTuple>, Option<&Bound<'_, PyDict>>) -> PyResult<Py<PyAny>>
        + Send
        + Sync
        + 'static,
{
    let function = PyCFunction::new_closure(py, None, None, body)?;
    let object = function.into_any();
    Ok(object.unbind())
}

fn load_stage(
    runtime: &Runtime,
    program: &CompiledProgram,
    globals: &SandboxGlobals,
) -> Result<LoadStage, Raised> {
    runtime.host.attach(|py| -> Result<LoadStage, Raised> {
        let namespace = build_globals(py, runtime, globals)?;
        let code = compile_program(py, runtime, program)?;
        let exec = checked(
            py,
            &runtime.interrupted,
            runtime.builtins.bind(py).getattr("exec"),
        )?;
        drop(checked(
            py,
            &runtime.interrupted,
            exec.call1((&code, &namespace)),
        )?);
        let lookup = checked(
            py,
            &runtime.interrupted,
            namespace.get_item("apply_guardrail"),
        )?;
        let Some(function) = lookup else {
            return Ok(LoadStage::Missing);
        };
        if !function.is_callable() {
            return Ok(LoadStage::NotCallable);
        }
        Ok(LoadStage::Ready(function.unbind()))
    })
}

fn compile_program<'py>(
    py: Python<'py>,
    runtime: &Runtime,
    program: &CompiledProgram,
) -> Result<Bound<'py, PyAny>, Raised> {
    let kwargs = PyDict::new(py);
    checked(
        py,
        &runtime.interrupted,
        kwargs.set_item("policy", runtime.policy.bind(py)),
    )?;
    let arguments = (program.original.as_str(), program.filename.as_str(), "exec");
    checked(
        py,
        &runtime.interrupted,
        runtime
            .library
            .compile_restricted
            .bind(py)
            .call(arguments, Some(&kwargs)),
    )
}

mod tests;
