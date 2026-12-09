//! Command-line adapters for the built-in model catalog and credential store.

use std::{
    error::Error,
    io::{self, BufRead, IsTerminal, Write},
    sync::Arc,
};

use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal::{disable_raw_mode, enable_raw_mode},
};

use crate::{
    catalog::{
        self, AuthKind, Catalog, CatalogError, Credential, CredentialKind, CredentialStore,
        Provider,
    },
    config, oauth,
};

/// Executes `goshcoder providers`.
pub fn providers_command() -> Result<(), Box<dyn Error>> {
    let catalog = Catalog::with_default_credentials()?;
    let mut rows = Vec::new();
    for provider in catalog.providers() {
        // A coding agent GoshCoder runs is installed or not, and pays its
        // own way: say which way.
        if provider.auth_kind == AuthKind::Agent {
            let overview = catalog.auth_overview(&provider.id);
            let (status, detail) = match overview.active {
                Some(mechanism) => (
                    "✓",
                    format!(
                        "installed · paid by: {}",
                        crate::advisor::billing(&provider.id, mechanism, &overview.environment)
                            .label
                    ),
                ),
                None => ("-", provider_setup_hint(&provider)),
            };
            rows.push((status, provider.id.clone(), provider.name.clone(), detail));
            continue;
        }
        let (status, detail) = match catalog.resolve_auth(&provider.id) {
            Ok(Some(authentication)) => {
                let ambient = if authentication.is_ambient() {
                    " (ambient)"
                } else {
                    ""
                };
                ("✓", format!("{}{}", authentication.source(), ambient))
            }
            // A credential of a sign-in GoshCoder no longer performs is why
            // the provider is not configured, and says what to do about it.
            Ok(None) => (
                "-",
                catalog
                    .retired_login(&provider.id)
                    .unwrap_or_else(|| provider_setup_hint(&provider)),
            ),
            // One dead login is that provider's problem, not a reason to
            // abandon the listing for every other provider.
            Err(error @ CatalogError::StoredLoginExpired { .. }) => ("!", error.to_string()),
            Err(error) => return Err(error.into()),
        };
        rows.push((status, provider.id.clone(), provider.name.clone(), detail));
    }
    let id_width = rows
        .iter()
        .map(|row| row.1.chars().count())
        .max()
        .unwrap_or(0);
    let name_width = rows
        .iter()
        .map(|row| row.2.chars().count())
        .max()
        .unwrap_or(0);
    for (status, id, name, detail) in rows {
        println!("{status} {id:<id_width$}  {name:<name_width$}  {detail}");
    }
    if let Some(warning) = catalog.credential_store_warning() {
        eprintln!("warning: {warning}; stored credentials were ignored");
    }
    Ok(())
}

/// Executes `goshcoder models [provider]`.
pub fn models_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let catalog = Catalog::with_default_credentials()?;
    if let Some(provider_id) = arguments.first() {
        let Some(provider) = catalog.provider(provider_id) else {
            return Err(command_error(unknown_provider_message(provider_id)));
        };
        print_models(&provider);
        return Ok(());
    }

    let configured = catalog.configured_provider_ids()?;
    if configured.is_empty() {
        eprintln!("No providers are configured. Run 'goshcoder providers' to see the options.");
        return Ok(());
    }
    for provider_id in configured {
        if let Some(provider) = catalog.provider(&provider_id) {
            print_models(&provider);
        }
    }
    Ok(())
}

const AUTH_USAGE: &str = "usage: goshcoder auth <subcommand>

  login <provider>   Sign in through the browser (openrouter)
  set <provider>     Store an API key for any provider
  list               Show stored credentials
  logout <provider>  Remove a stored credential

A coding agent GoshCoder runs (claude-code, codex-cli, copilot-cli, ...) keeps
its own sign-in: sign in with the agent itself, then choose one of its models.
`goshcoder providers` shows which providers are configured and how to set up the rest.";

/// Executes `goshcoder auth set|login|list|logout`.
pub fn auth_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let Some(subcommand) = arguments.first().map(String::as_str) else {
        return Err(command_error(AUTH_USAGE));
    };
    if matches!(subcommand, "help" | "-h" | "-help" | "--help") {
        println!("{AUTH_USAGE}");
        return Ok(());
    }
    let store = CredentialStore::default_file();
    match subcommand {
        "list" => {
            let credentials = store.list()?;
            if credentials.is_empty() {
                println!("No stored credentials.");
            } else {
                let width = credentials
                    .iter()
                    .map(|credential| credential.provider_id.chars().count())
                    .max()
                    .unwrap_or(0);
                let catalog = Catalog::with_default_credentials()?;
                for credential in credentials {
                    println!(
                        "{:<width$}  {}",
                        credential.provider_id,
                        stored_credential_label(
                            catalog.provider(&credential.provider_id).is_some(),
                            &credential.provider_id,
                            credential.kind.as_str(),
                        )
                    );
                }
            }
            Ok(())
        }
        "set" => {
            let Some(provider_id) = arguments.get(1) else {
                return Err(command_error("usage: goshcoder auth set <provider>"));
            };
            if arguments.len() > 2 {
                return Err(command_error(format!(
                    "auth set takes no key argument; it prompts for the key so it stays out of your shell history (or pipe it: echo $KEY | goshcoder auth set {provider_id})"
                )));
            }
            let catalog = Catalog::with_default_credentials()?;
            let Some(provider) = catalog.provider(provider_id) else {
                return Err(command_error(unknown_provider_message(provider_id)));
            };
            if provider.auth_kind == AuthKind::Agent {
                return Err(command_error(agent_sign_in_note(&provider)));
            }
            config::ensure_agent_dir()?;
            if store
                .read_raw(provider_id)?
                .is_some_and(|credential| credential.kind() == &CredentialKind::OAuth)
            {
                // A login GoshCoder cannot sign in to again is not replaced
                // in passing: another tool may use it, and giving it up for
                // a key billed per use is a step of its own.
                if let Some(retired) = stored_login_to_remove_first(&catalog, provider_id) {
                    return Err(command_error(retired));
                }
                // Only where GoshCoder has a sign-in can it be made again.
                let again = if oauth::login_flow(provider_id).is_some() {
                    format!("; `goshcoder auth login {provider_id}` signs in again")
                } else {
                    String::new()
                };
                eprintln!("note: this replaces your {provider_id} sign-in with an API key{again}.");
            }
            let key = read_secret(&format!("Enter the API key for {provider_id}: "))?;
            if key.is_empty() {
                return Err(command_error("no key provided"));
            }
            if let Some(note) = catalog::interpreted_key_note(&key) {
                eprintln!("note: {note}");
            }
            let mut credential = Credential::api_key(key);
            // Cloudflare resolves nothing from a key alone; the ids are
            // stored beside it so the provider is usable right away.
            // Azure needs to know which resource to call; a key alone is not
            // usable, so the endpoint is stored beside it unless the
            // environment already names one.
            if provider_id == "azure-openai-responses"
                && ["AZURE_OPENAI_BASE_URL", "AZURE_OPENAI_RESOURCE_NAME"]
                    .iter()
                    .all(|name| std::env::var_os(name).is_none_or(|value| value.is_empty()))
            {
                let endpoint = read_visible(
                    "Enter the Azure OpenAI resource name or base URL (https://<resource>.openai.azure.com/openai/v1): ",
                )?;
                if endpoint.is_empty() {
                    return Err(command_error("no Azure resource name or base URL provided"));
                }
                let name = if endpoint.contains("://") {
                    "AZURE_OPENAI_BASE_URL"
                } else {
                    "AZURE_OPENAI_RESOURCE_NAME"
                };
                credential.set_environment(name, endpoint);
            }
            for (name, prompt) in cloudflare_credential_fields(provider_id) {
                let value = read_secret(prompt)?;
                if value.is_empty() {
                    return Err(command_error(format!("no {name} provided")));
                }
                credential.set_environment(*name, value);
            }
            store.put(provider_id, credential)?;
            println!(
                "Stored an API key for {provider_id} in {}",
                config::auth_path().display()
            );
            // A subscription token pasted as a key is stored as asked, and
            // is no more usable for it.
            if let Some(retired) = catalog.retired_login(provider_id) {
                eprintln!("note: {retired}");
            }
            Ok(())
        }
        "login" => {
            let Some(provider_id) = arguments.get(1) else {
                return Err(command_error("usage: goshcoder auth login <provider>"));
            };
            let catalog = Catalog::with_default_credentials()?;
            let Some(listed) = catalog.provider(provider_id) else {
                return Err(command_error(unknown_provider_message(provider_id)));
            };
            if listed.auth_kind == AuthKind::Agent {
                return Err(command_error(agent_sign_in_note(&listed)));
            }
            let Some(provider) = oauth::login_flow(provider_id) else {
                return Err(command_error(no_sign_in_message(provider_id)));
            };
            config::ensure_agent_dir()?;
            let client = oauth::OAuthClient::system()?;
            let cancellation = oauth::CancellationToken::new();
            client.login_and_persist(
                provider,
                &store,
                Arc::new(TerminalOAuthInteraction),
                &oauth::ProcessEnvironment,
                &cancellation,
            )?;
            println!(
                "Logged in to {provider_id} with OAuth; credentials are stored in {}",
                config::auth_path().display()
            );
            Ok(())
        }
        "logout" => {
            let Some(provider_id) = arguments.get(1) else {
                return Err(command_error("usage: goshcoder auth logout <provider>"));
            };
            let catalog = Catalog::with_default_credentials()?;
            let provider = catalog.provider(provider_id);
            let stored = store.read_raw(provider_id)?.is_some();
            // A credential stored for a provider this version does not have
            // (an earlier version's, or pi's) can still be removed.
            if provider.is_none() && !stored {
                return Err(command_error(unknown_provider_message(provider_id)));
            }
            let was_blocked = catalog.retired_login(provider_id).is_some();
            if stored {
                store.delete(provider_id)?;
                println!("Removed the stored credential for {provider_id}.");
            } else {
                println!("No stored credential for {provider_id}.");
            }
            if let Some(note) = after_logout_note(&catalog, provider_id, was_blocked) {
                println!("{note}");
            }
            Ok(())
        }
        _ => Err(command_error(format!(
            "unknown auth subcommand {subcommand:?}\n\n{AUTH_USAGE}"
        ))),
    }
}

/// Blocking CLI presentation for the browser sign-in.
///
/// The authorization itself remains owned by `oauth`; this adapter only
/// renders its safe instructions and reads a pasted redirect.
struct TerminalOAuthInteraction;

impl oauth::OAuthInteraction for TerminalOAuthInteraction {
    fn prompt(&self, prompt: oauth::OAuthPrompt) -> oauth::Result<String> {
        prompt.cancellation.check()?;
        eprintln!();
        eprintln!("{}", prompt.message);
        // The placeholder is an example of what to paste (the redirect URL),
        // not a label; printed as one it reads like something to type.
        eprint!("> ");
        io::stderr()
            .flush()
            .map_err(|error| oauth::OAuthError::Callback(format!("write prompt: {error}")))?;

        let mut input = String::new();
        io::stdin()
            .lock()
            .read_line(&mut input)
            .map_err(|error| oauth::OAuthError::Callback(format!("read prompt: {error}")))?;
        prompt.cancellation.check()?;
        Ok(input.trim().to_owned())
    }

    fn notify(&self, event: oauth::OAuthEvent) {
        match event.kind {
            oauth::OAuthEventKind::AuthorizationUrl => {
                if let Some(url) = event.authorization_url {
                    eprintln!("Open this URL to continue login:\n{url}");
                }
                if !event.instructions.is_empty() {
                    eprintln!("{}", event.instructions);
                }
            }
            oauth::OAuthEventKind::Info | oauth::OAuthEventKind::Progress => {
                if !event.message.is_empty() {
                    eprintln!("{}", event.message);
                }
            }
        }
    }
}

fn print_models(provider: &Provider) {
    if provider.models().is_empty() {
        return;
    }
    println!("\n{} ({})", provider.name, provider.id);
    for model in provider.models() {
        println!("  {}/{}", provider.id, model.id);
    }
}

/// The values a Cloudflare provider needs beside its API key, with the prompt
/// `auth set` shows for each.
pub(crate) fn cloudflare_credential_fields(
    provider_id: &str,
) -> &'static [(&'static str, &'static str)] {
    match provider_id {
        "cloudflare-workers-ai" => {
            &[("CLOUDFLARE_ACCOUNT_ID", "Enter the Cloudflare account ID: ")]
        }
        "cloudflare-ai-gateway" => &[
            ("CLOUDFLARE_ACCOUNT_ID", "Enter the Cloudflare account ID: "),
            (
                "CLOUDFLARE_GATEWAY_ID",
                "Enter the Cloudflare AI Gateway ID: ",
            ),
        ],
        _ => &[],
    }
}

/// How `auth list` describes one stored credential: what it is, and whether
/// this version uses it. Entries it does not use (a provider it no longer
/// has, a login it no longer signs in with, another tool's) stay in the
/// file, which is shared, until `auth logout` removes them.
fn stored_credential_label(known_provider: bool, provider_id: &str, kind: &str) -> String {
    let what = match kind {
        "oauth" => "login (OAuth)",
        "api_key" => "API key",
        other => other,
    };
    if !known_provider {
        // Where an earlier version had the provider, what became of its plan.
        let removed = catalog::removed_provider(provider_id)
            .map(|removed| format!(". {removed}"))
            .unwrap_or_default();
        return format!(
            "{what} for a provider this version does not have; not used (`goshcoder auth logout {provider_id}` removes it){removed}"
        );
    }
    match kind {
        "oauth" if catalog::retired_sign_in(provider_id).is_some() => {
            "a login GoshCoder no longer uses (`goshcoder providers` says why)".to_owned()
        }
        "oauth" => "signed in (OAuth)".to_owned(),
        _ => what.to_owned(),
    }
}

/// What `auth logout` adds once the stored credential is gone. A key in the
/// environment keeps the provider usable, which would otherwise look like
/// the logout did not work; where the removed credential was a login
/// GoshCoder no longer uses, that key is what the provider is billed to from
/// here on, and the note says so. `was_blocked` is whether such a login (or
/// token) stood in the provider's way before the removal. For a provider
/// this version no longer has, the note is where its plan is used now.
fn after_logout_note(catalog: &Catalog, provider_id: &str, was_blocked: bool) -> Option<String> {
    if let Some(retired) = catalog.retired_login(provider_id) {
        return Some(retired);
    }
    // The credential of a provider this version no longer has: nothing was
    // using it, and the plan it belonged to is used another way.
    if let Some(removed) = catalog::removed_provider(provider_id) {
        return Some(removed);
    }
    if !catalog.is_configured(provider_id).unwrap_or(false) {
        return None;
    }
    let name = catalog
        .find_environment_keys(provider_id)
        .into_iter()
        .next()?;
    Some(if was_blocked {
        let billed = if catalog::retired_key_billed_per_use(provider_id).unwrap_or(true) {
            ", billed per use"
        } else {
            ""
        };
        format!(
            "{name} is set in your environment, so {provider_id} uses that key from now on{billed}."
        )
    } else {
        format!("{name} is still set in your environment, so {provider_id} remains configured.")
    })
}

/// Why an API key cannot be stored over the login `auth.json` holds for a
/// provider, when that login belongs to a sign-in GoshCoder no longer
/// performs: it has to be removed first, on purpose.
pub(crate) fn stored_login_to_remove_first(catalog: &Catalog, provider_id: &str) -> Option<String> {
    catalog::retired_sign_in(provider_id)?;
    let stored = catalog.credentials()?.read_raw(provider_id).ok()??;
    (*stored.kind() == CredentialKind::OAuth).then(|| {
        format!(
            "auth.json holds a login for {provider_id}, which storing a key would replace. {} Nothing was changed.",
            catalog
                .retired_login(provider_id)
                .unwrap_or_else(|| format!("Remove it first with `goshcoder auth logout {provider_id}`."))
        )
    })
}

/// The error for a provider id this version does not know, with what became
/// of the provider when an earlier version had it.
pub(crate) fn unknown_provider_message(provider_id: &str) -> String {
    match catalog::removed_provider(provider_id) {
        Some(removed) => format!("unknown provider {provider_id:?}. {removed}"),
        None => format!("unknown provider {provider_id:?}"),
    }
}

/// What `auth login` says for a provider GoshCoder has no sign-in for.
/// Someone who signed in here before is told where the plan went, not only
/// that a key is wanted.
fn no_sign_in_message(provider_id: &str) -> String {
    let retired = catalog::retired_sign_in(provider_id)
        .map(|note| format!(" ({note})"))
        .unwrap_or_default();
    format!(
        "{provider_id:?} does not support OAuth login; use `goshcoder auth set {provider_id}`{retired}"
    )
}

/// What to say to someone who tries to give GoshCoder a credential for a
/// coding agent it runs: there is none to give.
fn agent_sign_in_note(provider: &Provider) -> String {
    let command = crate::agents::sign_in_command(&provider.id);
    format!(
        "{name} is a coding agent GoshCoder runs for you. It keeps its own sign-in, and GoshCoder takes no key or login for it: run `{command}` in a terminal and sign in there, then choose one of its models ({id}/…).",
        name = provider.name,
        id = provider.id
    )
}

pub(crate) fn provider_setup_hint(provider: &Provider) -> String {
    // Nothing is set or stored for an agent GoshCoder runs; its variables
    // are listed to say who pays, not to be set.
    if provider.auth_kind == AuthKind::Agent {
        let command = crate::agents::sign_in_command(&provider.id);
        return format!(
            "not installed: install it, run `{command}` once and sign in there; GoshCoder then runs it for you"
        );
    }
    let environment = provider.env_keys.join(" or ");
    // Some providers are marked OAuth-capable without a login GoshCoder can
    // run; pointing at `auth login` there only leads to a refusal.
    if provider.supports_oauth && oauth::login_flow(&provider.id).is_some() {
        return format!(
            "run: goshcoder auth login {id}, or set {environment} / goshcoder auth set {id}",
            id = provider.id
        );
    }
    if provider.id == "azure-openai-responses" {
        return format!(
            "set {environment} and AZURE_OPENAI_BASE_URL (or AZURE_OPENAI_RESOURCE_NAME), or run: goshcoder auth set {}",
            provider.id
        );
    }
    if !environment.is_empty() {
        return format!(
            "set {environment}, or run: goshcoder auth set {}",
            provider.id
        );
    }
    match provider.id.as_str() {
        // Anthropic's key variables are resolved outside the catalog's
        // `env_keys`.
        "anthropic" => "set ANTHROPIC_API_KEY, or run: goshcoder auth set anthropic".to_owned(),
        "amazon-bedrock" => {
            "set AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY, AWS_PROFILE, or AWS_BEARER_TOKEN_BEDROCK"
                .to_owned()
        }
        "google-vertex" | "google-vertex-anthropic" => {
            "set GOOGLE_APPLICATION_CREDENTIALS, GOOGLE_CLOUD_PROJECT, and GOOGLE_CLOUD_LOCATION (or GOOGLE_CLOUD_API_KEY for express mode)"
                .to_owned()
        }
        "azure" | "azure-openai-responses" => {
            "set AZURE_OPENAI_API_KEY and AZURE_OPENAI_BASE_URL (or AZURE_OPENAI_RESOURCE_NAME)"
                .to_owned()
        }
        // Gateways are set up, not merely given a key.
        "aperture" => "run: goshcoder aperture onboarding".to_owned(),
        "omni" => "run: goshcoder omni setup, or set OMNIROUTE_URL".to_owned(),
        _ => format!("run: goshcoder auth set {}", provider.id),
    }
}

/// Reads one echoed line, for values that are not secret.
fn read_visible(prompt: &str) -> io::Result<String> {
    eprint!("{prompt}");
    io::stderr().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

pub(crate) fn read_secret(prompt: &str) -> io::Result<String> {
    let stdin = io::stdin();
    if !stdin.is_terminal() {
        let mut secret = String::new();
        stdin.lock().read_line(&mut secret)?;
        return Ok(secret.trim().to_owned());
    }

    eprint!("{prompt}");
    io::stderr().flush()?;
    let guard = RawModeGuard::enter()?;
    let result = (|| {
        let mut secret = String::new();
        loop {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind == KeyEventKind::Release {
                continue;
            }
            match key.code {
                KeyCode::Enter => return Ok(secret),
                KeyCode::Backspace => {
                    secret.pop();
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "input cancelled",
                    ));
                }
                KeyCode::Char(character)
                    if !key.modifiers.contains(KeyModifiers::CONTROL)
                        && !key.modifiers.contains(KeyModifiers::ALT) =>
                {
                    secret.push(character);
                }
                _ => {}
            }
        }
    })();
    drop(guard);
    eprintln!();
    result.map(|secret| secret.trim().to_owned())
}

struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> io::Result<Self> {
        enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
    }
}

fn command_error(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(io::Error::new(io::ErrorKind::InvalidInput, message.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Catalog, CredentialStore};
    use std::sync::Arc;

    #[test]
    fn setup_hints_explain_environment_oauth_and_ambient_providers() {
        let catalog = Catalog::with_environment(
            Some(Arc::new(CredentialStore::in_memory())),
            Arc::new(|_| None),
        )
        .expect("catalog");
        assert!(
            provider_setup_hint(&catalog.provider("openai").expect("OpenAI"))
                .contains("OPENAI_API_KEY")
        );
        assert!(
            provider_setup_hint(&catalog.provider("openrouter").expect("OpenRouter"))
                .contains("auth login openrouter")
        );
        assert!(
            provider_setup_hint(&catalog.provider("amazon-bedrock").expect("Bedrock"))
                .contains("AWS_ACCESS_KEY_ID")
        );
        assert_eq!(
            provider_setup_hint(&catalog.provider("openrouter").expect("OpenRouter")),
            "run: goshcoder auth login openrouter, or set OPENROUTER_API_KEY / goshcoder auth set openrouter"
        );
        // Radius is marked as a provider a login may be stored for, and has
        // no sign-in here to point at.
        assert_eq!(
            provider_setup_hint(&catalog.provider("radius").expect("Radius")),
            "set RADIUS_API_KEY, or run: goshcoder auth set radius"
        );
        // Anthropic, Meta, xAI and Kimi take an API key and have no sign-in
        // to offer.
        assert_eq!(
            provider_setup_hint(&catalog.provider("meta").expect("Meta")),
            "set META_API_KEY, or run: goshcoder auth set meta"
        );
        assert_eq!(
            provider_setup_hint(&catalog.provider("anthropic").expect("Anthropic")),
            "set ANTHROPIC_API_KEY, or run: goshcoder auth set anthropic"
        );
        assert_eq!(
            provider_setup_hint(&catalog.provider("xai").expect("xAI")),
            "set XAI_API_KEY, or run: goshcoder auth set xai"
        );
        assert_eq!(
            provider_setup_hint(&catalog.provider("kimi-coding").expect("Kimi")),
            "set KIMI_API_KEY, or run: goshcoder auth set kimi-coding"
        );
        for (provider, since) in [
            ("anthropic", "1.3.0"),
            ("meta", "1.3.0"),
            ("xai", "2.0.0"),
            ("kimi-coding", "2.0.0"),
        ] {
            assert!(oauth::login_flow(provider).is_none());
            let note = catalog::retired_sign_in(provider).expect("a note");
            assert!(
                note.starts_with(&format!("as of {since} GoshCoder no longer signs in to ")),
                "{note}"
            );
            // `auth login` says where the plan went, not only that a key is
            // wanted.
            assert_eq!(
                no_sign_in_message(provider),
                format!(
                    "{provider:?} does not support OAuth login; use `goshcoder auth set {provider}` ({note})"
                )
            );
        }
        assert_eq!(
            no_sign_in_message("mistral"),
            "\"mistral\" does not support OAuth login; use `goshcoder auth set mistral`"
        );
        assert_eq!(
            catalog::retired_sign_in("anthropic").as_deref(),
            Some(
                "as of 1.3.0 GoshCoder no longer signs in to a Claude Pro/Max subscription. To use the plan, install Claude Code and run GoshCoder with `-m claude-code/default`."
            )
        );
        assert_eq!(
            catalog::retired_sign_in("xai").as_deref(),
            Some(
                "as of 2.0.0 GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`."
            )
        );
        assert_eq!(
            catalog::retired_sign_in("kimi-coding").as_deref(),
            Some(
                "as of 2.0.0 GoshCoder no longer signs in to a Kimi Code plan. To use the plan, install Kimi Code CLI and run GoshCoder with `-m kimi-cli/default`."
            )
        );
        assert_eq!(catalog::retired_sign_in("openai"), None);
        // A provider that is gone has no sign-in to have retired: what is
        // said of it is that it was removed, and what is used instead.
        for (removed, since, agent) in [
            ("meta-muse", "1.2.0", "muse-code/default"),
            ("grok-cli", "1.3.0", "grok-build/default"),
            ("openai-codex", "2.0.0", "codex-cli/default"),
            ("github-copilot", "2.0.0", "copilot-cli/default"),
        ] {
            assert!(catalog.provider(removed).is_none());
            assert_eq!(catalog::retired_sign_in(removed), None);
            let message = unknown_provider_message(removed);
            assert!(
                message.starts_with(&format!(
                    "unknown provider {removed:?}. The {removed} provider was removed in {since}: "
                )),
                "{message}"
            );
            assert!(message.ends_with(&format!("`-m {agent}`.")), "{message}");
        }
        assert_eq!(
            unknown_provider_message("openai-codex"),
            "unknown provider \"openai-codex\". The openai-codex provider was removed in 2.0.0: GoshCoder no longer signs in to a ChatGPT plan. To use the plan, install Codex and run GoshCoder with `-m codex-cli/default`."
        );
        assert_eq!(
            unknown_provider_message("acme"),
            "unknown provider \"acme\""
        );
        // A coding agent GoshCoder runs is installed, not configured: its
        // hint names the program and never a variable to set or a key to
        // store, even where variables are listed to say who pays.
        for (provider, program) in [
            ("muse-code", "`muse`"),
            ("antigravity", "`agy`"),
            ("codex-cli", "`codex`"),
            ("claude-code", "`claude`"),
            ("copilot-cli", "`copilot login`"),
            ("kiro-cli", "`kiro-cli login`"),
            ("kimi-cli", "`kimi login`"),
            ("mistral-vibe", "`vibe --setup`"),
            ("opencode-cli", "`opencode auth login`"),
            ("grok-build", "`grok login`"),
            ("devin-cli", "`devin auth login`"),
        ] {
            let listed = catalog.provider(provider).expect("an agent");
            let hint = provider_setup_hint(&listed);
            assert!(hint.contains(program), "{provider}: {hint}");
            assert!(
                !hint.contains("auth set") && !hint.contains("API_KEY") && !hint.contains("_USE_"),
                "{provider}: {hint}"
            );
            let note = agent_sign_in_note(&listed);
            assert!(
                note.contains(program) && note.contains("takes no key"),
                "{note}"
            );
        }
    }

    /// Removing a login GoshCoder no longer uses is how a user moves to the
    /// provider's API on purpose: the logout says what is used from then on.
    #[test]
    fn logging_out_of_a_retired_login_says_what_is_billed_from_then_on() {
        let catalog_with = |store: &Arc<CredentialStore>, values: &'static [(&str, &str)]| {
            Catalog::with_environment(
                Some(Arc::clone(store)),
                Arc::new(move |name| {
                    values
                        .iter()
                        .find(|(candidate, _)| *candidate == name)
                        .map(|(_, value)| (*value).to_owned())
                }),
            )
            .expect("catalog")
            .with_dynamic_paths(catalog::DynamicPaths::disabled())
        };
        let login = || Credential::oauth("access", "refresh", i64::MAX);

        for (provider, values, variable, billed) in [
            (
                "anthropic",
                &[("ANTHROPIC_API_KEY", "sk-ant-api03-key")][..],
                "ANTHROPIC_API_KEY",
                ", billed per use",
            ),
            (
                "meta",
                &[("META_API_KEY", "meta-key")][..],
                "META_API_KEY",
                ", billed per use",
            ),
            (
                "xai",
                &[("XAI_API_KEY", "xai-key")][..],
                "XAI_API_KEY",
                ", billed per use",
            ),
            // A Kimi Code key draws on the same membership.
            (
                "kimi-coding",
                &[("KIMI_API_KEY", "kimi-key")][..],
                "KIMI_API_KEY",
                "",
            ),
        ] {
            let store = Arc::new(CredentialStore::in_memory());
            store.put(provider, login()).expect("store");
            let catalog = catalog_with(&store, values);
            // Storing a key over the login is refused; nothing is removed.
            let refusal = stored_login_to_remove_first(&catalog, provider).expect("refused");
            assert!(refusal.contains("which storing a key would replace"));
            assert!(refusal.contains(&catalog.retired_login(provider).expect("explained")));
            assert!(store.read_raw(provider).expect("read").is_some());

            let was_blocked = catalog.retired_login(provider).is_some();
            assert!(was_blocked);
            store.delete(provider).expect("log out");
            assert_eq!(
                after_logout_note(&catalog, provider, was_blocked),
                Some(format!(
                    "{variable} is set in your environment, so {provider} uses that key from now on{billed}."
                ))
            );
            assert!(stored_login_to_remove_first(&catalog, provider).is_none());
        }

        // A subscription token in the environment is still in the way.
        let store = Arc::new(CredentialStore::in_memory());
        store.put("anthropic", login()).expect("store");
        let token = catalog_with(
            &store,
            &[
                ("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat01-token"),
                ("ANTHROPIC_API_KEY", "sk-ant-api03-key"),
            ],
        );
        store.delete("anthropic").expect("log out");
        let note = after_logout_note(&token, "anthropic", true).expect("a note");
        assert!(
            note.starts_with("The Claude subscription token in ANTHROPIC_OAUTH_TOKEN is not used"),
            "{note}"
        );

        // An ordinary logout keeps its wording; with nothing left, no note.
        let store = Arc::new(CredentialStore::in_memory());
        let ordinary = catalog_with(&store, &[("OPENAI_API_KEY", "openai-key")]);
        assert_eq!(
            after_logout_note(&ordinary, "openai", false).as_deref(),
            Some("OPENAI_API_KEY is still set in your environment, so openai remains configured.")
        );
        assert_eq!(after_logout_note(&ordinary, "mistral", false), None);
        // A provider this version no longer has: its credential is removed,
        // and the note is where its plan is used now.
        for removed in ["meta-muse", "grok-cli", "openai-codex", "github-copilot"] {
            assert_eq!(
                after_logout_note(&ordinary, removed, false),
                catalog::removed_provider(removed)
            );
        }
        assert_eq!(
            after_logout_note(&ordinary, "github-copilot", false).as_deref(),
            Some(
                "The github-copilot provider was removed in 2.0.0: GoshCoder no longer signs in to a GitHub Copilot plan. To use the plan, install GitHub Copilot CLI and run GoshCoder with `-m copilot-cli/default`."
            )
        );
        // Only a retired login is guarded; a provider with a sign-in is not.
        store.put("openrouter", login()).expect("store");
        assert!(stored_login_to_remove_first(&ordinary, "openrouter").is_none());

        // `auth list` says which stored entries this version uses.
        assert_eq!(
            stored_credential_label(true, "openrouter", "oauth"),
            "signed in (OAuth)"
        );
        for retired in ["anthropic", "meta", "xai", "kimi-coding"] {
            assert_eq!(
                stored_credential_label(true, retired, "oauth"),
                "a login GoshCoder no longer uses (`goshcoder providers` says why)"
            );
            assert_eq!(stored_credential_label(true, retired, "api_key"), "API key");
        }
        assert_eq!(
            stored_credential_label(true, "openai", "api_key"),
            "API key"
        );
        assert_eq!(
            stored_credential_label(true, "anthropic", "oauth"),
            "a login GoshCoder no longer uses (`goshcoder providers` says why)"
        );
        assert_eq!(
            stored_credential_label(true, "anthropic", "api_key"),
            "API key"
        );
        assert_eq!(
            stored_credential_label(false, "pi-only", "oauth"),
            "login (OAuth) for a provider this version does not have; not used (`goshcoder auth logout pi-only` removes it)"
        );
        assert_eq!(
            stored_credential_label(false, "grok-cli", "oauth"),
            "login (OAuth) for a provider this version does not have; not used (`goshcoder auth logout grok-cli` removes it). The grok-cli provider was removed in 1.3.0: GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`."
        );
        assert_eq!(
            stored_credential_label(false, "openai-codex", "oauth"),
            "login (OAuth) for a provider this version does not have; not used (`goshcoder auth logout openai-codex` removes it). The openai-codex provider was removed in 2.0.0: GoshCoder no longer signs in to a ChatGPT plan. To use the plan, install Codex and run GoshCoder with `-m codex-cli/default`."
        );
        assert_eq!(stored_credential_label(true, "openai", "future"), "future");
    }

    #[test]
    fn model_listing_only_uses_configured_provider_ids_without_leaking_keys() {
        let credentials = Arc::new(CredentialStore::in_memory());
        credentials
            .put("openai", Credential::api_key("secret"))
            .expect("store credential");
        let catalog = Catalog::with_environment(
            Some(credentials),
            Arc::new(|name| (name == "UNUSED").then_some("unused".to_owned())),
        )
        .expect("catalog");
        assert_eq!(
            catalog
                .configured_provider_ids()
                .expect("configured providers"),
            vec!["openai"]
        );
        assert!(
            catalog
                .resolve_auth("openai")
                .expect("resolve auth")
                .is_some()
        );
    }
}
