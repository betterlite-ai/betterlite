use betterlite_models::decisions::Json;

use crate::api::batch_output_usage::{BatchOutputProvider, BatchOutputProviders};

// B1039's usage providers plus the native-row test betterlite-vertex owns; the async service needs both to be thread-safe.
pub trait BatchCostProviders: BatchOutputProviders + Send + Sync {
    fn is_native_vertex_output_row(&self, row: &Json) -> bool;
}

// _uses_native_vertex_output: only a vertex_ai batch reads native rows, and a named model with the flag set or a native first row decides it
pub(super) fn uses_native_vertex_output(
    provider: BatchOutputProvider,
    model_name: Option<&str>,
    first_row: Option<&Json>,
    disable_output_transformation: bool,
    providers: &dyn BatchCostProviders,
) -> bool {
    if provider != BatchOutputProvider::VertexAi {
        return false;
    }
    if model_name.is_some() && disable_output_transformation {
        return true;
    }
    first_row.is_some_and(|row| providers.is_native_vertex_output_row(row))
}
