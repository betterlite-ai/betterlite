use std::convert::Infallible;

use crate::api::skills::hook::execution::{SandboxFile, SandboxOutcome, SkillFiles, SkillsSandbox};
use crate::api::skills::hook::settings::HookSettings;
use crate::skills::sandbox::executor::{SandboxExecutor, SandboxRequest};
use crate::skills::sandbox::session::SessionOpener;

// same_name_method rejects a SkillsSandbox::execute on SandboxExecutor, whose inherent execute has that name
pub struct SkillsSandboxAdapter<S> {
    pub(super) executor: SandboxExecutor<S>,
}

impl<S: SessionOpener> SkillsSandbox for SkillsSandboxAdapter<S> {
    type Error = Infallible;

    async fn execute(
        &self,
        code: &str,
        skill_files: &SkillFiles,
    ) -> Result<SandboxOutcome, Infallible> {
        let request = SandboxRequest {
            code,
            skill_files,
            requirements: None,
        };
        let outcome = self.executor.execute(request).await;
        Ok(SandboxOutcome {
            output: Some(outcome.output),
            error: Some(outcome.error),
            files: outcome
                .files
                .into_iter()
                .map(|file| SandboxFile {
                    name: file.name,
                    mime_type: file.mime_type,
                    content_base64: file.content_base64,
                })
                .collect(),
        })
    }
}

// SkillsInjectionHook builds its executor with no kwargs, so the image stays the backend default
#[must_use]
pub const fn sandbox_executor<S>(settings: &HookSettings, opener: S) -> SkillsSandboxAdapter<S>
where
    S: SessionOpener,
{
    SkillsSandboxAdapter {
        executor: SandboxExecutor {
            opener,
            image: None,
            timeout: settings.sandbox_timeout,
        },
    }
}
