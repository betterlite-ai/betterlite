use std::io::{Result, Write as _, stdout};

use betterlite_auth::fallback_budget::ROUTER_FALLBACK_BUDGET_CHECK;

// check_instantiation: the module-level predicate exists, and its is_enforced callable reads the settings view it holds
fn main() -> Result<()> {
    let check = &ROUTER_FALLBACK_BUDGET_CHECK;
    let enforced = (check.is_enforced)(check.settings);
    let line = format!("router_fallback_budget_check is_enforced={enforced}\n");
    stdout().write_all(line.as_bytes())
}
