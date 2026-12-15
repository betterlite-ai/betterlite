use pyo3::exceptions::PySyntaxError;
use pyo3::types::{
    PyAny, PyAnyMethods as _, PyCFunction, PyDict, PyIterator, PyRef, PyTuple, PyTupleMethods as _,
    PyType,
};
use pyo3::{Bound, Py, PyResult, Python, pyclass, pymethods};

use crate::custom_code_execution::deadline;
use crate::custom_code_execution::inplacevar::InplaceOp;

use super::error::interrupted_error;

pub(crate) struct RustGuards {
    pub(crate) getiter: Py<PyAny>,
    pub(crate) inplacevar: Py<PyAny>,
    pub(crate) budget_ok: Py<PyAny>,
}

pub(crate) fn build_rust_guards(py: Python<'_>, interrupted: &Py<PyType>) -> PyResult<RustGuards> {
    let operator = py.import("operator")?.into_any().unbind();
    Ok(RustGuards {
        getiter: build_getiter(py, interrupted)?,
        inplacevar: build_inplacevar(py, &operator)?,
        budget_ok: build_budget_ok(py, interrupted)?,
    })
}

fn build_budget_ok(py: Python<'_>, interrupted: &Py<PyType>) -> PyResult<Py<PyAny>> {
    let type_object = interrupted.clone_ref(py);
    let function = PyCFunction::new_closure(
        py,
        None,
        None,
        move |args: &Bound<'_, PyTuple>, _kwargs: Option<&Bound<'_, PyDict>>| -> PyResult<bool> {
            if deadline::budget_ok().is_err() {
                return Err(interrupted_error(args.py(), &type_object));
            }
            Ok(true)
        },
    )?;
    Ok(function.into_any().unbind())
}

fn build_getiter(py: Python<'_>, interrupted: &Py<PyType>) -> PyResult<Py<PyAny>> {
    let type_object = interrupted.clone_ref(py);
    let function = PyCFunction::new_closure(
        py,
        None,
        None,
        move |args: &Bound<'_, PyTuple>,
              _kwargs: Option<&Bound<'_, PyDict>>|
              -> PyResult<Py<PyAny>> {
            let iterable = args.get_item(0)?;
            let inner = PyIterator::from_object(&iterable)?;
            let guard = args.py();
            let iterator = Py::new(
                guard,
                BudgetedIterator {
                    inner: inner.unbind(),
                    interrupted: type_object.clone_ref(guard),
                },
            )?;
            Ok(iterator.into_any())
        },
    )?;
    Ok(function.into_any().unbind())
}

fn build_inplacevar(py: Python<'_>, operator: &Py<PyAny>) -> PyResult<Py<PyAny>> {
    let operator_module = operator.clone_ref(py);
    let function = PyCFunction::new_closure(
        py,
        None,
        None,
        move |args: &Bound<'_, PyTuple>,
              _kwargs: Option<&Bound<'_, PyDict>>|
              -> PyResult<Py<PyAny>> {
            let symbol = args.get_item(0)?.extract::<String>()?;
            let operation = InplaceOp::from_symbol(&symbol)
                .map_err(|error| PySyntaxError::new_err(error.to_string()))?;
            let left = args.get_item(1)?;
            let right = args.get_item(2)?;
            let python = args.py();
            operator_module
                .bind(python)
                .getattr(operator_name(operation))?
                .call1((left, right))
                .map(Bound::unbind)
        },
    )?;
    Ok(function.into_any().unbind())
}

const fn operator_name(operation: InplaceOp) -> &'static str {
    match operation {
        InplaceOp::Add => "iadd",
        InplaceOp::Subtract => "isub",
        InplaceOp::Multiply => "imul",
        InplaceOp::TrueDivide => "itruediv",
        InplaceOp::FloorDivide => "ifloordiv",
        InplaceOp::Modulo => "imod",
        InplaceOp::Power => "ipow",
        InplaceOp::MatrixMultiply => "imatmul",
        InplaceOp::BitAnd => "iand",
        InplaceOp::BitOr => "ior",
        InplaceOp::BitXor => "ixor",
        InplaceOp::ShiftLeft => "ilshift",
        InplaceOp::ShiftRight => "irshift",
    }
}

#[pyclass(module = "betterlite.guardrails.custom_code")]
struct BudgetedIterator {
    inner: Py<PyIterator>,
    interrupted: Py<PyType>,
}

#[pymethods]
impl BudgetedIterator {
    const fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let item = self.inner.bind(py).call_method0("__next__")?;
        if deadline::budget_ok().is_err() {
            return Err(interrupted_error(py, &self.interrupted));
        }
        Ok(item.unbind())
    }
}
