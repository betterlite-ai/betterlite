pub(crate) mod calls;
mod create;
pub(crate) mod executors;
mod headers;
mod lend;
pub mod pipeline;
mod stream;
mod tests;

use std::sync::Arc;

pub(crate) type SharedCalls = Arc<calls::InteractionCalls>;
