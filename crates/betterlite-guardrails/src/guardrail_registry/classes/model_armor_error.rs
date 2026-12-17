#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum ModelArmorBuildError {}

impl ModelArmorBuildError {
    // no value exists until B10301 adds a variant, so a mutant of this body never runs
    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub const fn skips_startup(self) -> bool {
        match self {}
    }
}
