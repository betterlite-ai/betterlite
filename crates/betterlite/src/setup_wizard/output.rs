use super::{Launcher, WizardError, WizardIo, WizardOutcome};
use crate::terminal_styling::{bold, dim, green, grey};
use secrecy::{ExposeSecret as _, SecretString};
use std::env::current_exe;
use std::io;
use std::path::Path;

fn divider(io: &mut WizardIo<'_>) -> io::Result<()> {
    writeln!(
        io.writer,
        "\n{}\n",
        dim(&format!("  {}", "\u{254c}".repeat(74)), io.colors)
    )?;
    io.writer.flush()
}
fn client(io: &mut WizardIo<'_>, port: u16, master: &SecretString) -> io::Result<()> {
    writeln!(
        io.writer,
        "    export OPENAI_BASE_URL=http://localhost:{port}"
    )?;
    writeln!(
        io.writer,
        "    export OPENAI_API_KEY={}\n",
        master.expose_secret()
    )
}
pub(super) fn success(
    io: &mut WizardIo<'_>,
    path: &Path,
    port: u16,
    master: &SecretString,
) -> io::Result<()> {
    divider(io)?;
    writeln!(
        io.writer,
        "  {} \u{2192} {}\n",
        green("\u{2714} Config saved", io.colors),
        bold(&path.display().to_string(), io.colors)
    )?;
    writeln!(io.writer, "  {}\n", bold("To start your proxy:", io.colors))?;
    writeln!(
        io.writer,
        "    {} litellm --config {} --port {port}\n",
        grey("$", io.colors),
        path.display()
    )?;
    writeln!(
        io.writer,
        "  {}\n",
        bold("Then set your client:", io.colors)
    )?;
    client(io, port, master)?;
    writeln!(
        io.writer,
        "{}\n",
        dim(&format!("  {}", "\u{254c}".repeat(74)), io.colors)
    )
}
pub(super) fn offer(
    io: &mut WizardIo<'_>,
    path: &Path,
    port: u16,
    master: &SecretString,
    launcher: &dyn Launcher,
) -> Result<WizardOutcome, WizardError> {
    let answer = io.ask("Start the proxy now?", "(Y/n)")?.to_lowercase();
    if !["", "y", "yes"].contains(&answer.as_str()) {
        writeln!(
            io.writer,
            "\n  Run {} whenever you're ready.\n",
            bold(&format!("litellm --config {}", path.display()), io.colors)
        )?;
        writeln!(
            io.writer,
            "{}\n",
            grey(
                &format!("  Quick test once running:  curl http://localhost:{port}/health"),
                io.colors
            )
        )?;
        return Ok(WizardOutcome::Saved);
    }
    starting(io, port, master)?;
    let args = vec![
        "--config".to_owned(),
        path.display().to_string(),
        "--port".to_owned(),
        port.to_string(),
    ];
    let error = match current_exe() {
        Ok(executable) => launcher.exec(&executable, &args),
        Err(error) => error,
    };
    writeln!(
        io.writer,
        "\n  {} {error}",
        bold("\u{2718} Could not start proxy:", io.colors)
    )?;
    writeln!(
        io.writer,
        "  Run manually:  litellm --config {} --port {port}\n",
        path.display()
    )?;
    Ok(WizardOutcome::LaunchFailed)
}
fn starting(io: &mut WizardIo<'_>, port: u16, master: &SecretString) -> io::Result<()> {
    divider(io)?;
    writeln!(
        io.writer,
        "  {} http://localhost:{port}\n",
        bold("Proxy is starting on", io.colors)
    )?;
    writeln!(
        io.writer,
        "{}\n",
        grey(
            "  Your proxy is OpenAI-compatible. Point any OpenAI SDK at it:",
            io.colors
        )
    )?;
    client(io, port, master)?;
    writeln!(
        io.writer,
        "{}\n",
        grey("  Quick test (in another terminal):", io.colors)
    )?;
    writeln!(io.writer, "    curl http://localhost:{port}/health\n")?;
    writeln!(io.writer, "{}\n", grey("  Dashboard:", io.colors))?;
    writeln!(
        io.writer,
        "    http://localhost:{port}/ui  {}",
        grey("(login with your master key)", io.colors)
    )?;
    divider(io)?;
    writeln!(
        io.writer,
        "  {} Starting\u{2026}  {}\n",
        green("\u{2714}", io.colors),
        grey("(Ctrl+C to stop)", io.colors)
    )?;
    io.writer.flush()
}
