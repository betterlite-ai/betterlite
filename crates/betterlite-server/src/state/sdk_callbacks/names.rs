#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InterceptionName {
    Compression,
    Websearch,
    CodeInterpreter,
}

impl InterceptionName {
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "compression_interception" => Some(Self::Compression),
            "websearch_interception" => Some(Self::Websearch),
            "code_interpreter_interception" => Some(Self::CodeInterpreter),
            _ => None,
        }
    }
}
