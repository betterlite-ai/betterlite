pub mod completion;
pub mod early_exit;
pub mod exchange;
pub mod input;
pub mod path;
pub mod state;

#[cfg(test)]
mod tests;

#[cfg(test)]
#[path = "success_completion/tests/support.rs"]
pub(crate) mod test_support;
