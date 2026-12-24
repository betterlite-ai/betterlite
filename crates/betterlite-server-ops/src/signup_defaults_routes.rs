pub mod budgets;
pub mod decode;
pub mod error;
pub mod record;
pub mod references;
pub mod routes;
pub mod service;
pub mod state;
pub mod user_defaults;

mod tests;

#[cfg(any(test, feature = "testing"))]
#[path = "signup_defaults_routes/fixtures/mod.rs"]
pub mod testing;
