use std::error::Error;
use std::ptr;

#[must_use]
pub fn error_chain<'error>(
    err: &'error (dyn Error + 'static),
) -> Vec<&'error (dyn Error + 'static)> {
    let mut chain: Vec<&'error (dyn Error + 'static)> = Vec::new();
    let mut next = Some(err);
    while let Some(current) = next {
        if chain.iter().any(|seen| ptr::addr_eq(*seen, current)) {
            break;
        }
        chain.push(current);
        next = current.source();
    }
    chain
}

mod tests;
