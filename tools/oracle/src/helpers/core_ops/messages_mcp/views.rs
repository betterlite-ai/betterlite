use betterlite_core::api::responses_mcp_selection::records::SelectionDiagnostic;
use betterlite_models::decisions::Json;
use serde::Serialize;

use super::script::{Call, Effect, Script, lock};

#[derive(Serialize)]
struct Output {
    response: Json,
    calls: Vec<Call>,
    effects: Vec<Effect>,
    diagnostics: Vec<SelectionDiagnostic>,
}

pub(super) fn answer(
    script: &Script<'_>,
    response: Json,
    diagnostics: Vec<SelectionDiagnostic>,
) -> Result<serde_json::Value, serde_json::Error> {
    let calls = lock(&script.calls).clone();
    let effects = lock(&script.effects).clone();
    serde_json::to_value(Output {
        response,
        calls,
        effects,
        diagnostics,
    })
}
