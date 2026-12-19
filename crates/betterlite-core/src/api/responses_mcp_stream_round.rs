#![expect(
    clippy::struct_excessive_bools,
    clippy::too_many_lines,
    reason = "the pinned constructor's field and flag set is one struct literal"
)]

pub mod compose;
pub mod error;
pub mod events;
pub mod input;
pub mod log;
pub mod phase;
pub mod provider;
pub mod round;
pub mod step;

mod tests;
