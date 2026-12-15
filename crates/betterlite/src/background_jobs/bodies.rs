mod adapters;
pub mod error;
pub mod finops;
pub mod inputs;
mod jobs;
mod locks;
pub mod ports;
mod tests;
mod trigger;

use crate::background_jobs::inputs::BackgroundJobHandles;

pub type JobBodyError = error::JobBodyError;
pub type JobBodyInputs = inputs::JobBodyInputs;
pub type SpendFlushInputs = inputs::SpendFlushInputs;

pub fn job_handles(inputs: inputs::JobBodyInputs) -> BackgroundJobHandles {
    jobs::job_handles(inputs)
}
