use super::config::Environment;
use super::{KeyCheck, MasterKeySource, WizardError, WizardIo};
use crate::provider_selection::Provider;
use crate::styled_input::styled_input;
use crate::terminal_styling::{bold, green, grey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use secrecy::{ExposeSecret as _, SecretString};

pub(super) fn collect(
    io: &mut WizardIo<'_>,
    providers: &[&Provider],
    checks: &dyn KeyCheck,
) -> Result<Environment, WizardError> {
    introduction(io)?;
    let mut env = Environment::new();
    for provider in providers {
        let Some(name) = provider.env_key else {
            writeln!(
                io.writer,
                "  {}: {}",
                green(provider.name, io.colors),
                grey("no key needed (uses local Ollama)", io.colors)
            )?;
            continue;
        };
        let key = prompt(io, provider)?;
        if key.expose_secret().is_empty() {
            continue;
        }
        for (extra, hint) in provider.extra_keys.iter().zip(provider.extra_hints) {
            let value = SecretString::from(io.ask(extra, hint)?);
            if !value.expose_secret().is_empty() {
                env.insert((*extra).to_owned(), value);
            }
        }
        if provider.needs_api_base {
            azure(io, provider, &mut env)?;
        }
        env.insert(name.to_owned(), validate(io, provider, key, checks)?);
    }
    Ok(env)
}
fn azure(
    io: &mut WizardIo<'_>,
    provider: &Provider,
    env: &mut Environment,
) -> Result<(), WizardError> {
    let base = SecretString::from(io.ask(
        "Azure endpoint URL",
        provider.api_base_hint.unwrap_or_default(),
    )?);
    if !base.expose_secret().is_empty() {
        env.insert(
            format!(
                "_LITELLM_AZURE_AI_API_BASE_{}",
                provider.id.as_str().to_uppercase()
            ),
            base,
        );
    }
    let deployment = SecretString::from(io.ask("Azure deployment name", "(e.g. my-gpt4o)")?);
    if !deployment.expose_secret().is_empty() {
        env.insert(
            format!(
                "_LITELLM_AZURE_DEPLOYMENT_{}",
                provider.id.as_str().to_uppercase()
            ),
            deployment,
        );
    }
    Ok(())
}
fn prompt(io: &mut WizardIo<'_>, provider: &Provider) -> Result<SecretString, WizardError> {
    let mut key = read_key(io, provider)?;
    while key.expose_secret().is_empty() {
        writeln!(
            io.writer,
            "{}",
            grey(
                "  Key is required. Leave blank to skip this provider.",
                io.colors
            )
        )?;
        let answer = styled_input(
            &grey("  Skip? (y/N): ", io.colors),
            io.is_tty,
            io.reader,
            io.writer,
        )?;
        if answer.eq_ignore_ascii_case("y") {
            break;
        }
        key = read_key(io, provider)?;
    }
    Ok(key)
}
fn validate(
    io: &mut WizardIo<'_>,
    provider: &Provider,
    mut key: SecretString,
    checks: &dyn KeyCheck,
) -> Result<SecretString, WizardError> {
    let Some(model) = provider.test_model else {
        return Ok(key);
    };
    loop {
        writeln!(
            io.writer,
            "  {}",
            grey(
                &format!("Testing connection to {}...", provider.name),
                io.colors
            )
        )?;
        io.writer.flush()?;
        if connected(io, provider, checks.check(model, key.expose_secret()))? {
            return Ok(key);
        }
        if !io.ask("Re-enter key?", "(y/N)")?.eq_ignore_ascii_case("y") {
            return Ok(key);
        }
        let replacement = read_key(io, provider)?;
        if replacement.expose_secret().is_empty() {
            return Ok(key);
        }
        key = replacement;
    }
}
pub(super) fn settings(
    io: &mut WizardIo<'_>,
    random: &dyn MasterKeySource,
) -> Result<(u16, SecretString), WizardError> {
    io.section("Proxy settings")?;
    writeln!(io.writer)?;
    let port = loop {
        let raw = io.ask("Port", "[4000]")?;
        if raw.is_empty() {
            break 4000;
        }
        if raw.bytes().all(|byte| byte.is_ascii_digit())
            && let Ok(parsed) = raw.parse::<u16>()
            && parsed != 0
        {
            break parsed;
        }
        writeln!(
            io.writer,
            "{}",
            grey("  Enter a valid port number (1\u{2013}65535).", io.colors)
        )?;
    };
    let entered = SecretString::from(io.ask("Master key", "[auto-generate]")?);
    let master = if entered.expose_secret().is_empty() {
        SecretString::from(format!("sk-{}", URL_SAFE_NO_PAD.encode(random.bytes()?)))
    } else {
        entered
    };
    Ok((port, master))
}

fn introduction(io: &mut WizardIo<'_>) -> Result<(), WizardError> {
    io.section("Enter your API keys")?;
    writeln!(
        io.writer,
        "{}",
        grey(
            "  Keys are stored only in the generated config file.",
            io.colors
        )
    )?;
    writeln!(
        io.writer,
        "{}\n",
        grey(
            "  Tip: add litellm_config.yaml to .gitignore to avoid committing secrets.",
            io.colors
        )
    )?;
    Ok(())
}

fn connected(io: &mut WizardIo<'_>, provider: &Provider, valid: bool) -> Result<bool, WizardError> {
    let report = if valid {
        format!(
            "  {} {} connected successfully",
            green("\u{2714}", io.colors),
            bold(provider.name, io.colors)
        )
    } else {
        format!(
            "  \u{2718} {} {}",
            bold(provider.name, io.colors),
            grey("\u{2014} invalid API key", io.colors)
        )
    };
    writeln!(io.writer, "{report}")?;
    Ok(valid)
}

fn read_key(io: &mut WizardIo<'_>, provider: &Provider) -> Result<SecretString, WizardError> {
    io.ask(
        &format!("{} API key", bold(provider.name, io.colors)),
        provider.key_hint.unwrap_or_default(),
    )
    .map(SecretString::from)
}
