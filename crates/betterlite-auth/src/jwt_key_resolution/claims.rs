use betterlite_paths::paths::lookup::find;
use betterlite_paths::paths::{Document, PathLimits};

use crate::auth_errors::conversion::AuthFailure;

// the dot-path bounds B213's other JWT claim readers use
const CLAIM_PATH_LIMITS: PathLimits = PathLimits {
    max_path_bytes: 8192,
    max_depth: 256,
    max_selectors: 256,
    max_visits: 100_000,
};

// get_nested_value(...): a path that matches nothing and a present null are both a missing claim.
pub fn claim_value(claims: &Document, field: &str) -> Result<Option<Document>, Box<AuthFailure>> {
    match find(&CLAIM_PATH_LIMITS, claims, field) {
        Ok(Some(found)) if !found.json.is_null() => Ok(Some(found)),
        Ok(Some(_) | None) => Ok(None),
        Err(source) => Err(Box::new(AuthFailure::Other {
            message: format!(
                "the JWT claim path {field:?} is outside the dot-path limits: {source}"
            ),
            param: None,
        })),
    }
}
