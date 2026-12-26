use thiserror::Error;

use crate::api::fal::edit::error::FalEditError;
use crate::api::fal::flux::FluxError;
use crate::api::fal::ideogram::error::IdeogramError;
use crate::api::fal::images::error::FalImageError;
use crate::api::fal::stable_diffusion::error::StableDiffusionError;

// a Fal profile's own failure, kept with its message
#[derive(Debug, Error)]
pub enum FalConfigError {
    #[error(transparent)]
    Fal(#[from] FalImageError),
    #[error(transparent)]
    Edit(#[from] FalEditError),
    #[error(transparent)]
    Flux(#[from] FluxError),
    #[error(transparent)]
    Ideogram(#[from] IdeogramError),
    #[error(transparent)]
    StableDiffusion(#[from] StableDiffusionError),
}
