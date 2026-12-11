#![cfg(test)]

use super::Launches;
use crate::setup_wizard::{WizardIo, WizardOutcome, output};
use secrecy::SecretString;
use std::io::Cursor;
use std::path::Path;

#[test]
fn success_and_manual_output_match() {
    let mut reader = Cursor::new("no\n");
    let mut bytes = Vec::new();
    let mut io = WizardIo {
        reader: &mut reader,
        writer: &mut bytes,
        is_tty: false,
        colors: false,
    };
    let master = SecretString::from("given-key");
    output::success(&mut io, Path::new("/config.yaml"), 4000, &master).unwrap();
    assert_eq!(
        output::offer(
            &mut io,
            Path::new("/config.yaml"),
            4000,
            &master,
            &Launches::default()
        )
        .unwrap(),
        WizardOutcome::Saved
    );
    let divider = format!("  {}", "\u{254c}".repeat(74));
    let expected = format!(
        "\n{divider}\n\n  \u{2714} Config saved \u{2192} /config.yaml\n\n  To start your proxy:\n\n    $ litellm --config /config.yaml --port 4000\n\n  Then set your client:\n\n    export OPENAI_BASE_URL=http://localhost:4000\n    export OPENAI_API_KEY=given-key\n\n{divider}\n\n  \u{276f} Start the proxy now? (Y/n): \n  Run litellm --config /config.yaml whenever you're ready.\n\n  Quick test once running:  curl http://localhost:4000/health\n\n"
    );
    assert_eq!(String::from_utf8(bytes).unwrap(), expected);
}
#[test]
fn launch_output_matches() {
    let mut reader = Cursor::new("\n");
    let mut bytes = Vec::new();
    let mut io = WizardIo {
        reader: &mut reader,
        writer: &mut bytes,
        is_tty: false,
        colors: false,
    };
    assert_eq!(
        output::offer(
            &mut io,
            Path::new("/config.yaml"),
            4000,
            &SecretString::from("given-key"),
            &Launches::default()
        )
        .unwrap(),
        WizardOutcome::LaunchFailed
    );
    let divider = format!("  {}", "\u{254c}".repeat(74));
    let expected = format!(
        "  \u{276f} Start the proxy now? (Y/n): \n{divider}\n\n  Proxy is starting on http://localhost:4000\n\n  Your proxy is OpenAI-compatible. Point any OpenAI SDK at it:\n\n    export OPENAI_BASE_URL=http://localhost:4000\n    export OPENAI_API_KEY=given-key\n\n  Quick test (in another terminal):\n\n    curl http://localhost:4000/health\n\n  Dashboard:\n\n    http://localhost:4000/ui  (login with your master key)\n\n{divider}\n\n  \u{2714} Starting\u{2026}  (Ctrl+C to stop)\n\n\n  \u{2718} Could not start proxy: launch refused\n  Run manually:  litellm --config /config.yaml --port 4000\n\n"
    );
    assert_eq!(String::from_utf8(bytes).unwrap(), expected);
}
