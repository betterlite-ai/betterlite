use betterlite_config::sections::classifier_context as section;

// ComplexityRouterConfig's pinned declaration defaults, as the config section resolves them
pub const DEFAULT_WINDOW_SIZE: usize = section::DEFAULT_WINDOW_SIZE;
pub const DEFAULT_BUDGET_CHARS: usize = section::DEFAULT_BUDGET_CHARS;
pub const DEFAULT_PER_TURN_CHARS: Option<usize> = section::DEFAULT_PER_TURN_CHARS;
pub const DEFAULT_INCLUDE_ASSISTANT_TURNS: bool = section::DEFAULT_INCLUDE_ASSISTANT_TURNS;

// the four context bounds one classification call applies; B329's cross-field checks have already run
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextSettings {
    pub window_size: usize,
    pub budget_chars: usize,
    pub per_turn_chars: Option<usize>,
    pub include_assistant_turns: bool,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            window_size: DEFAULT_WINDOW_SIZE,
            budget_chars: DEFAULT_BUDGET_CHARS,
            per_turn_chars: DEFAULT_PER_TURN_CHARS,
            include_assistant_turns: DEFAULT_INCLUDE_ASSISTANT_TURNS,
        }
    }
}

impl ContextSettings {
    #[must_use]
    pub const fn from_config(config: &section::Config) -> Self {
        Self {
            window_size: config.classifier_context_window_size,
            budget_chars: config.classifier_context_budget_chars,
            per_turn_chars: config.classifier_context_per_turn_chars,
            include_assistant_turns: config.classifier_context_include_assistant_turns,
        }
    }
}
