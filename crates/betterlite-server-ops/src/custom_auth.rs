use betterlite_auth::auth_errors::conversion::AuthFailure;

pub mod expiry;
pub mod flags;
pub mod hook;
pub mod post;
mod token;

mod tests;

// AuthFailure is 176 bytes, past clippy's result_large_err limit; every check boxes it at its boundary
pub type Failure = Box<AuthFailure>;
