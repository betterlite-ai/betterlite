use std::fmt;

use super::CallType;

mod tests;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookCallType {
    Known(CallType),
    Unlisted(&'static str),
}

impl HookCallType {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Known(call_type) => <&'static str>::from(call_type),
            Self::Unlisted(name) => name,
        }
    }
}

impl fmt::Debug for HookCallType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(call_type) => fmt::Debug::fmt(call_type, formatter),
            Self::Unlisted(name) => formatter.debug_tuple("Unlisted").field(name).finish(),
        }
    }
}

impl PartialEq<CallType> for HookCallType {
    fn eq(&self, other: &CallType) -> bool {
        match self {
            Self::Known(call_type) => call_type == other,
            Self::Unlisted(_) => false,
        }
    }
}

impl PartialEq<HookCallType> for CallType {
    fn eq(&self, other: &HookCallType) -> bool {
        match other {
            HookCallType::Known(call_type) => self == call_type,
            HookCallType::Unlisted(_) => false,
        }
    }
}
