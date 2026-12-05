use crate::loader::{ConfigError, EnvironmentLookup};
use crate::raw::RawNumber;
use crate::resolve::{resolve_number, resolve_string};

use super::{
    Config, DEFAULT_BUDGET_CHARS, DEFAULT_INCLUDE_ASSISTANT, DEFAULT_PER_TURN_CHARS,
    DEFAULT_WINDOW_SIZE, PATH_ROOT, RawFlag, RawRouterConfig,
};

const ENV_MARKER: &str = "os.environ/";

// the four classifier_context_* keys of one deployment, normalized the way the section reads them
pub(super) fn context_config<L>(
    raw: RawRouterConfig,
    index: usize,
    lookup: &L,
) -> Result<Config, ConfigError>
where
    L: EnvironmentLookup,
{
    let prefix = format!("model_list.{index}.{PATH_ROOT}");
    let window = size(
        raw.window_size,
        &format!("{prefix}.classifier_context_window_size"),
        DEFAULT_WINDOW_SIZE,
        lookup,
    )?;
    let budget = size(
        raw.budget_chars,
        &format!("{prefix}.classifier_context_budget_chars"),
        DEFAULT_BUDGET_CHARS,
        lookup,
    )?;
    let per_turn = optional_size(
        raw.per_turn_chars,
        &format!("{prefix}.classifier_context_per_turn_chars"),
        lookup,
    )?;
    let include_assistant = flag(
        raw.include_assistant,
        &format!("{prefix}.classifier_context_include_assistant_turns"),
        lookup,
        DEFAULT_INCLUDE_ASSISTANT,
    )?;
    Ok(Config {
        window_size: window,
        budget_chars: budget,
        per_turn_chars: per_turn,
        include_assistant_turns: include_assistant,
    })
}

// a quoted count is text to the declared int; only an os.environ reference may be text
fn reject_quoted(value: &RawNumber, path: &str) -> Result<(), ConfigError> {
    match value {
        RawNumber::Text(text) if !text.starts_with(ENV_MARKER) => Err(invalid(path)),
        RawNumber::Integer(_)
        | RawNumber::Float(_)
        | RawNumber::Boolean(_)
        | RawNumber::Text(_) => Ok(()),
    }
}

// a whole count at or above zero; an absent key takes the default
fn size<L>(
    value: Option<RawNumber>,
    path: &str,
    default: usize,
    lookup: &L,
) -> Result<usize, ConfigError>
where
    L: EnvironmentLookup,
{
    if let Some(number) = &value {
        reject_quoted(number, path)?;
    }
    Ok(resolve_number(value, path, lookup, parse_size)?.unwrap_or(default))
}

// the optional per-turn cap: absent or an empty variable leaves it unset, and a declared zero is refused
fn optional_size<L>(
    value: Option<RawNumber>,
    path: &str,
    lookup: &L,
) -> Result<Option<usize>, ConfigError>
where
    L: EnvironmentLookup,
{
    if let Some(number) = &value {
        reject_quoted(number, path)?;
    }
    match resolve_number(value, path, lookup, parse_size)? {
        None => Ok(DEFAULT_PER_TURN_CHARS),
        Some(0) => Err(invalid(path)),
        Some(found) => Ok(Some(found)),
    }
}

// an os.environ/ reference resolves once here, and an empty variable counts as unset
fn flag<L>(
    declared: Option<RawFlag>,
    path: &str,
    lookup: &L,
    default: bool,
) -> Result<bool, ConfigError>
where
    L: EnvironmentLookup,
{
    let Some(raw) = declared else {
        return Ok(default);
    };
    match raw {
        RawFlag::Literal(found) => Ok(found),
        RawFlag::Text(text) if !text.starts_with(ENV_MARKER) => Err(invalid(path)),
        RawFlag::Text(text) => {
            let name = text.strip_prefix(ENV_MARKER).unwrap_or(path).to_owned();
            let resolved = resolve_string(text, path, lookup)?;
            Ok(betterlite_env::flag(&name, &resolved)?.unwrap_or(default))
        }
    }
}

// usize, not the u32 the sibling sections use: the budget counts characters of arbitrary requests
fn parse_size(text: &str, path: &str) -> Result<usize, ConfigError> {
    text.parse::<usize>()
        .map_err(|source| ConfigError::InvalidInteger {
            path: path.to_owned(),
            source,
        })
}

fn invalid(path: &str) -> ConfigError {
    ConfigError::InvalidScalar {
        path: path.to_owned(),
        value: false,
    }
}
