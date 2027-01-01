mod bridge;
pub(crate) mod calls;
mod create;
pub(crate) mod executors;
mod headers;
mod lend;
pub mod pipeline;
mod polls;
mod stream;
mod tests;

use std::sync::Arc;

use crate::app::spend::budget::InteractionRelease;

pub(crate) type SharedCalls = Arc<calls::InteractionCalls<InteractionRelease>>;
