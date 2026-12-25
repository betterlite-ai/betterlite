use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use thiserror::Error;

// Python refuses a ** param that repeats a keyword the call already passes, so the call never runs
#[derive(Debug, Error)]
#[error("acompletion() got multiple values for keyword argument '{name}'")]
pub struct RepeatedKeyword {
    pub name: String,
}

// acompletion(model=..., ..., **params): the fixed keywords first, then each param in the order the call holds them
pub fn keyword_arguments(
    mut fixed: IndexMap<String, Json>,
    params: IndexMap<String, Json>,
) -> Result<IndexMap<String, Json>, RepeatedKeyword> {
    for (name, value) in params {
        if fixed.contains_key(&name) {
            return Err(RepeatedKeyword { name });
        }
        fixed.insert(name, value);
    }
    Ok(fixed)
}
