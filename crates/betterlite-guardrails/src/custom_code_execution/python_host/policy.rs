use pyo3::types::{
    PyAny, PyAnyMethods as _, PyDict, PyDictMethods as _, PyList, PyTuple, PyTupleMethods as _,
};
use pyo3::{Bound, Py, PyResult, Python};

use super::object_closure;

const DELEGATED_METHODS: [(&str, &str); 4] = [
    ("visit_AsyncFunctionDef", "visit_FunctionDef"),
    ("visit_AsyncFor", "node_contents_visit"),
    ("visit_AsyncWith", "node_contents_visit"),
    ("visit_Await", "node_contents_visit"),
];

pub(crate) fn build_policy(
    py: Python<'_>,
    base: &Py<PyAny>,
    ast: &Py<PyAny>,
    copy_locations: &Py<PyAny>,
) -> PyResult<Py<PyAny>> {
    let functools = py.import("functools")?;
    let partialmethod = functools.getattr("partialmethod")?;
    let namespace = PyDict::new(py);
    for (name, target) in DELEGATED_METHODS {
        let function = delegated_closure(py, target)?;
        let descriptor = partialmethod.call1((function,))?;
        namespace.set_item(name, descriptor)?;
    }
    let syntax_tree = ast.clone_ref(py);
    let location_copier = copy_locations.clone_ref(py);
    let while_function = object_closure(
        py,
        move |args: &Bound<'_, PyTuple>,
              _kwargs: Option<&Bound<'_, PyDict>>|
              -> PyResult<Py<PyAny>> {
            let receiver = args.get_item(0)?;
            let node = args.get_item(1)?;
            let visited = receiver.call_method1("node_contents_visit", (node,))?;
            let python = args.py();
            let bounded = bounded_while(
                python,
                syntax_tree.bind(python),
                location_copier.bind(python),
                &visited,
            )?;
            Ok(bounded.unbind())
        },
    )?;
    let while_descriptor = partialmethod.call1((while_function,))?;
    namespace.set_item("visit_While", while_descriptor)?;
    policy_base(py, base, &namespace)
}

fn delegated_closure(py: Python<'_>, target: &'static str) -> PyResult<Py<PyAny>> {
    object_closure(
        py,
        move |args: &Bound<'_, PyTuple>,
              _kwargs: Option<&Bound<'_, PyDict>>|
              -> PyResult<Py<PyAny>> {
            args.get_item(0)?
                .call_method1(target, (args.get_item(1)?,))
                .map(Bound::unbind)
        },
    )
}

fn policy_base(
    py: Python<'_>,
    base: &Py<PyAny>,
    namespace: &Bound<'_, PyDict>,
) -> PyResult<Py<PyAny>> {
    let builtins = py.import("builtins")?;
    let bases = PyTuple::new(py, [base.bind(py)])?;
    builtins
        .getattr("type")?
        .call1(("AsyncAwareTransformer", bases, namespace))
        .map(Bound::unbind)
}

fn bounded_while<'py>(
    py: Python<'py>,
    ast: &Bound<'py, PyAny>,
    copy_locations: &Bound<'py, PyAny>,
    visited: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let test = visited.getattr("test")?;
    let budget = budget_check(py, ast)?;
    let and_operator = ast.getattr("And")?.call0()?;
    let values = PyList::new(py, [budget, test.clone()])?;
    let bool_op = ast.getattr("BoolOp")?.call1((and_operator, values))?;
    drop(copy_locations.call1((&bool_op, &test))?);
    let kwargs = PyDict::new(py);
    kwargs.set_item("test", &bool_op)?;
    kwargs.set_item("body", visited.getattr("body")?)?;
    kwargs.set_item("orelse", visited.getattr("orelse")?)?;
    let bounded = ast.getattr("While")?.call((), Some(&kwargs))?;
    drop(copy_locations.call1((&bounded, visited))?);
    Ok(bounded)
}

fn budget_check<'py>(py: Python<'py>, ast: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let name_kwargs = PyDict::new(py);
    name_kwargs.set_item("id", "_budget_ok_")?;
    name_kwargs.set_item("ctx", ast.getattr("Load")?.call0()?)?;
    let function = ast.getattr("Name")?.call((), Some(&name_kwargs))?;
    let call_kwargs = PyDict::new(py);
    call_kwargs.set_item("func", function)?;
    call_kwargs.set_item("args", PyList::empty(py))?;
    call_kwargs.set_item("keywords", PyList::empty(py))?;
    ast.getattr("Call")?.call((), Some(&call_kwargs))
}
