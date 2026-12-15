use pyo3::types::{
    PyAny, PyAnyMethods as _, PyCFunction, PyDict, PyDictMethods as _, PyList, PyTuple,
    PyTupleMethods as _,
};
use pyo3::{Bound, Py, PyResult, Python};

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
        let descriptor = delegated_method(py, &partialmethod, target)?;
        namespace.set_item(name, descriptor)?;
    }
    let while_descriptor = while_method(py, &partialmethod, ast, copy_locations)?;
    namespace.set_item("visit_While", while_descriptor)?;
    let builtins = py.import("builtins")?;
    let bases = PyTuple::new(py, [base.bind(py)])?;
    let transformer =
        builtins
            .getattr("type")?
            .call1(("AsyncAwareTransformer", bases, namespace))?;
    Ok(transformer.unbind())
}

fn delegated_method<'py>(
    py: Python<'py>,
    partialmethod: &Bound<'py, PyAny>,
    target: &'static str,
) -> PyResult<Bound<'py, PyAny>> {
    let function = PyCFunction::new_closure(
        py,
        None,
        None,
        move |args: &Bound<'_, PyTuple>,
              _kwargs: Option<&Bound<'_, PyDict>>|
              -> PyResult<Py<PyAny>> {
            let receiver = args.get_item(0)?;
            let node = args.get_item(1)?;
            receiver.call_method1(target, (node,)).map(Bound::unbind)
        },
    )?;
    partialmethod.call1((function,))
}

fn while_method<'py>(
    py: Python<'py>,
    partialmethod: &Bound<'py, PyAny>,
    ast: &Py<PyAny>,
    copy_locations: &Py<PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let syntax_tree = ast.clone_ref(py);
    let location_copier = copy_locations.clone_ref(py);
    let function = PyCFunction::new_closure(
        py,
        None,
        None,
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
    partialmethod.call1((function,))
}

fn bounded_while<'py>(
    py: Python<'py>,
    ast: &Bound<'py, PyAny>,
    copy_locations: &Bound<'py, PyAny>,
    visited: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let test = visited.getattr("test")?;
    let bounded_test = budget_bool_op(py, ast, copy_locations, &test)?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("test", &bounded_test)?;
    kwargs.set_item("body", visited.getattr("body")?)?;
    kwargs.set_item("orelse", visited.getattr("orelse")?)?;
    let bounded = ast_node(ast, "While", &kwargs)?;
    drop(copy_locations.call1((&bounded, visited))?);
    Ok(bounded)
}

fn budget_bool_op<'py>(
    py: Python<'py>,
    ast: &Bound<'py, PyAny>,
    copy_locations: &Bound<'py, PyAny>,
    test: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    let budget = budget_check(py, ast)?;
    let and_operator = ast.getattr("And")?.call0()?;
    let values = PyList::new(py, [budget, test.clone()])?;
    let bool_op = ast.getattr("BoolOp")?.call1((and_operator, values))?;
    drop(copy_locations.call1((&bool_op, test))?);
    Ok(bool_op)
}

fn budget_check<'py>(py: Python<'py>, ast: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    let name_kwargs = PyDict::new(py);
    name_kwargs.set_item("id", "_budget_ok_")?;
    name_kwargs.set_item("ctx", ast.getattr("Load")?.call0()?)?;
    let function = ast_node(ast, "Name", &name_kwargs)?;
    let call_kwargs = PyDict::new(py);
    call_kwargs.set_item("func", function)?;
    call_kwargs.set_item("args", PyList::empty(py))?;
    call_kwargs.set_item("keywords", PyList::empty(py))?;
    ast_node(ast, "Call", &call_kwargs)
}

fn ast_node<'py>(
    ast: &Bound<'py, PyAny>,
    name: &str,
    kwargs: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    ast.getattr(name)?.call((), Some(kwargs))
}
