use std::convert::Infallible;

use crate::api::skills::hook::execution::{SandboxFile, SandboxOutcome, SkillFiles, SkillsSandbox};
use crate::api::skills::hook::settings::HookSettings;
use crate::skills::sandbox::collector::GeneratedFile;
use crate::skills::sandbox::executor::{SandboxExecutor, SandboxRequest};
use crate::skills::sandbox::session::SessionOpener;

impl<S: SessionOpener> SkillsSandbox for SandboxExecutor<S> {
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
        let outcome = SandboxExecutor::execute(self, request).await;
        Ok(SandboxOutcome {
            output: Some(outcome.output),
            error: Some(outcome.error),
            files: outcome.files.into_iter().map(sandbox_file).collect(),
        })
    }
}

// SkillsInjectionHook builds its executor with no kwargs, so the image stays the backend default
#[must_use]
pub const fn sandbox_executor<S: SessionOpener>(
    settings: &HookSettings,
    opener: S,
) -> SandboxExecutor<S> {
    SandboxExecutor {
        opener,
        image: None,
        timeout: settings.sandbox_timeout,
    }
}

const fn sandbox_file(file: GeneratedFile) -> SandboxFile {
    SandboxFile {
        name: file.name,
        mime_type: file.mime_type,
        content_base64: file.content_base64,
    }
}
