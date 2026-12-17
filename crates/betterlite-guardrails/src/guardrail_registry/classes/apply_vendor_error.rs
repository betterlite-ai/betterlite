#[derive(Clone, Copy, Debug, thiserror::Error)]
pub enum ApplyVendorError {}

impl ApplyVendorError {
    // no value exists until B10303 adds a variant, so a mutant of this body never runs
    #[must_use]
    #[cfg_attr(test, mutants::skip)]
    pub const fn skips_startup(self) -> bool {
        match self {}
    }
}
