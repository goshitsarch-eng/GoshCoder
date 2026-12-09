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
    config, grok_accounts, grok_cli, meta_muse, oauth,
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
            Ok(None) => ("-", provider_setup_hint(&provider)),
            // One dead OAuth login is that provider's problem, not a reason to
            // abandon the listing for every other provider.
            Err(error @ CatalogError::OAuthRefreshFailed { .. }) => ("!", error.to_string()),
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
            return Err(command_error(format!("unknown provider {provider_id:?}")));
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

  login <provider>   Sign in through the browser or a device code
                     (anthropic, openai-codex, grok-cli, xai, meta, meta-muse, kimi-coding,
                     openrouter)
  set <provider>     Store an API key for any provider
  list               Show stored credentials
  logout <provider>  Remove a stored credential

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
                for credential in credentials {
                    let kind = match credential.kind.as_str() {
                        "oauth" => "signed in (OAuth)",
                        "api_key" => "API key",
                        other => other,
                    };
                    println!("{:<width$}  {kind}", credential.provider_id);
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
                return Err(command_error(format!("unknown provider {provider_id:?}")));
            };
            if provider.auth_kind == AuthKind::Agent {
                return Err(command_error(agent_sign_in_note(&provider)));
            }
            if provider.auth_kind == AuthKind::OAuthOnly {
                let alternative = if provider_id == "openai-codex" {
                    "; for the OpenAI API use `goshcoder auth set openai`"
                } else {
                    ""
                };
                return Err(command_error(format!(
                    "{provider_id} signs in with a subscription and takes no API key; run `goshcoder auth login {provider_id}`{alternative}"
                )));
            }
            config::ensure_agent_dir()?;
            if store
                .read_raw(provider_id)?
                .is_some_and(|credential| credential.kind() == &CredentialKind::OAuth)
            {
                eprintln!(
                    "note: this replaces your {provider_id} sign-in with an API key; `goshcoder auth login {provider_id}` signs in again."
                );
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
            Ok(())
        }
        "login" => {
            let Some(provider_id) = arguments.get(1) else {
                return Err(command_error("usage: goshcoder auth login <provider>"));
            };
            let catalog = Catalog::with_default_credentials()?;
            let Some(listed) = catalog.provider(provider_id) else {
                return Err(command_error(format!("unknown provider {provider_id:?}")));
            };
            if listed.auth_kind == AuthKind::Agent {
                return Err(command_error(agent_sign_in_note(&listed)));
            }
            let Some(provider) = oauth::OAuthProviderId::parse(provider_id) else {
                return Err(command_error(format!(
                    "{provider_id:?} does not support OAuth login; use `goshcoder auth set {provider_id}`"
                )));
            };
            if oauth::metadata_for(provider).flow_support == oauth::OAuthFlowSupport::MetadataOnly {
                return Err(command_error(format!(
                    "no OAuth login flow is available for {provider_id:?}; use `goshcoder auth set {provider_id}`"
                )));
            }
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
            catalog.clear_oauth_refresh_failure(provider_id);
            println!(
                "Logged in to {provider_id} with OAuth; credentials are stored in {}",
                config::auth_path().display()
            );
            if provider == oauth::OAuthProviderId::MetaMuse {
                refresh_muse_models(&catalog);
            }
            Ok(())
        }
        "logout" => {
            let Some(provider_id) = arguments.get(1) else {
                return Err(command_error("usage: goshcoder auth logout <provider>"));
            };
            let catalog = Catalog::with_default_credentials()?;
            let Some(provider) = catalog.provider(provider_id) else {
                return Err(command_error(format!("unknown provider {provider_id:?}")));
            };
            if store.read_raw(provider_id)?.is_none() {
                println!("No stored credential for {provider_id}.");
            } else {
                store.delete(provider_id)?;
                println!("Removed the stored credential for {provider_id}.");
            }
            // A key in the environment keeps the provider usable, which would
            // otherwise look like the logout did not work.
            if let Some(name) = provider
                .env_keys
                .iter()
                .find(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
            {
                println!(
                    "{name} is still set in your environment, so {provider_id} remains configured."
                );
            }
            Ok(())
        }
        _ => Err(command_error(format!(
            "unknown auth subcommand {subcommand:?}\n\n{AUTH_USAGE}"
        ))),
    }
}

const GROK_CLI_USAGE: &str = "usage: goshcoder grok-cli <subcommand>

  usage                        Show the subscription's weekly usage
  accounts                     List the saved Grok CLI accounts
  accounts add [label]         Add an account and sign in to it
  accounts login <n>           Sign in to an account again
  accounts logout <n>          Sign out of an account
  accounts rename <n> <label>  Rename an account
  accounts remove <n>          Remove an account (Account 1 stays)
  accounts use <n>             Make an account the default for new sessions

Accounts are named by their number in the list, their label, or their id.";

/// Executes `goshcoder grok-cli usage|accounts`.
pub fn grok_cli_command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let words = arguments.iter().map(String::as_str).collect::<Vec<_>>();
    let catalog = Catalog::with_default_credentials()?;
    match words.as_slice() {
        ["usage"] => {
            let agent_dir = catalog
                .dynamic_paths()
                .agent_dir
                .clone()
                .unwrap_or_else(config::agent_dir);
            println!(
                "{}",
                grok_cli::usage_report(&catalog, &agent_dir, "").join("\n\n")
            );
            Ok(())
        }
        ["accounts", rest @ ..] => {
            config::ensure_agent_dir()?;
            let accounts = grok_accounts::Accounts::new(&catalog);
            let output = grok_accounts::cli_command(&accounts, rest, &|client| {
                client
                    .login(
                        oauth::OAuthProviderId::GrokCli,
                        Arc::new(TerminalOAuthInteraction),
                        &oauth::ProcessEnvironment,
                        &oauth::CancellationToken::new(),
                    )
                    .map_err(|error| error.to_string())
            })
            .map_err(command_error)?;
            println!("{output}");
            Ok(())
        }
        ["help" | "-h" | "--help"] => {
            println!("{GROK_CLI_USAGE}");
            Ok(())
        }
        _ => Err(command_error(GROK_CLI_USAGE)),
    }
}

/// Blocking CLI presentation for the provider-neutral OAuth flow.
///
/// Browser and device authorization remain owned by `oauth`; this adapter only
/// renders their safe instructions and turns a user selection or pasted
/// redirect into the value expected by the selected provider.
struct TerminalOAuthInteraction;

impl oauth::OAuthInteraction for TerminalOAuthInteraction {
    fn prompt(&self, prompt: oauth::OAuthPrompt) -> oauth::Result<String> {
        prompt.cancellation.check()?;
        eprintln!();
        eprintln!("{}", prompt.message);
        for (index, option) in prompt.options.iter().enumerate() {
            if option.description.is_empty() {
                eprintln!("  {}. {}", index + 1, option.label);
            } else {
                eprintln!("  {}. {} — {}", index + 1, option.label, option.description);
            }
        }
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
        let input = input.trim().to_owned();
        if prompt.kind == oauth::OAuthPromptKind::Select {
            return Ok(select_oauth_option(&input, &prompt.options));
        }
        Ok(input)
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
            oauth::OAuthEventKind::DeviceCode => {
                eprintln!(
                    "Open {} and enter code {} (expires in {} minutes).",
                    event.verification_uri,
                    event.user_code,
                    event.expires_in_seconds.div_ceil(60)
                );
            }
            oauth::OAuthEventKind::Info | oauth::OAuthEventKind::Progress => {
                if !event.message.is_empty() {
                    eprintln!("{}", event.message);
                }
            }
        }
    }
}

/// Loads Meta's live Muse Spark list right after login, as pi fetches an
/// extension's models once it has a credential. A failure only costs the live
/// list; the bundled models stay selectable.
fn refresh_muse_models(catalog: &Catalog) {
    let cancellation = oauth::CancellationToken::with_timeout(meta_muse::REQUEST_TIMEOUT);
    let refreshed = meta_muse::models_transport()
        .and_then(|transport| meta_muse::refresh_model_cache(catalog, &transport, &cancellation));
    match refreshed {
        Ok(Some(count)) => println!("Meta lists {count} Muse Spark models for this subscription."),
        Ok(None) => {}
        Err(error) => eprintln!(
            "warning: could not load Meta's Muse Spark model list ({error}); the bundled models remain available"
        ),
    }
}

fn select_oauth_option(input: &str, options: &[oauth::OAuthPromptOption]) -> String {
    if let Ok(index) = input.parse::<usize>()
        && let Some(option) = index.checked_sub(1).and_then(|index| options.get(index))
    {
        return option.id.clone();
    }
    input.to_owned()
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

/// What to say to someone who tries to give GoshCoder a credential for a
/// coding agent it runs: there is none to give.
fn agent_sign_in_note(provider: &Provider) -> String {
    let program = crate::agents::program(&provider.id);
    format!(
        "{name} is a coding agent GoshCoder runs for you. It keeps its own sign-in, and GoshCoder takes no key or login for it: run `{program}` in a terminal and sign in there, then choose one of its models ({id}/…).",
        name = provider.name,
        id = provider.id
    )
}

pub(crate) fn provider_setup_hint(provider: &Provider) -> String {
    // Nothing is set or stored for an agent GoshCoder runs; its variables
    // are listed to say who pays, not to be set.
    if provider.auth_kind == AuthKind::Agent {
        let program = crate::agents::program(&provider.id);
        return format!(
            "not installed: install it, run `{program}` once and sign in there; GoshCoder then runs it for you"
        );
    }
    let environment = provider.env_keys.join(" or ");
    // Some providers are marked OAuth-capable without a login GoshCoder can
    // run; pointing at `auth login` there only leads to a refusal.
    let login_available = provider.supports_oauth
        && oauth::OAuthProviderId::parse(&provider.id).is_some_and(|id| {
            oauth::metadata_for(id).flow_support == oauth::OAuthFlowSupport::Implemented
        });
    if login_available {
        // Anthropic's key variables are resolved outside the catalog's
        // `env_keys`, which only lists them for providers without OAuth.
        let environment = match provider.id.as_str() {
            "anthropic" => "ANTHROPIC_API_KEY".to_owned(),
            _ => environment,
        };
        return match (environment.is_empty(), provider.id.as_str()) {
            // A ChatGPT subscription has no API key; that is `openai`. Meta
            // Muse Code refuses keys outright; that is `meta`.
            (_, "openai-codex" | "meta-muse") => {
                format!("run: goshcoder auth login {}", provider.id)
            }
            // Grok CLI takes a login or a bearer token, never a stored key.
            (_, "grok-cli") => format!(
                "run: goshcoder auth login {}, or set {}",
                provider.id,
                grok_cli::TOKEN_ENV
            ),
            (true, _) => format!(
                "run: goshcoder auth login {id}, or goshcoder auth set {id} for an API key",
                id = provider.id
            ),
            (false, _) => format!(
                "run: goshcoder auth login {id}, or set {environment} / goshcoder auth set {id}",
                id = provider.id
            ),
        };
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
        // A subscription-only provider must not suggest `auth set`.
        assert_eq!(
            provider_setup_hint(&catalog.provider("meta-muse").expect("Meta Muse")),
            "run: goshcoder auth login meta-muse"
        );
        assert!(
            provider_setup_hint(&catalog.provider("meta").expect("Meta"))
                .contains("goshcoder auth set meta")
        );
        // A coding agent GoshCoder runs is installed, not configured: its
        // hint names the program and never a variable to set or a key to
        // store, even where variables are listed to say who pays.
        for (provider, program) in [
            ("muse-code", "`muse`"),
            ("antigravity", "`agy`"),
            ("codex-cli", "`codex`"),
            ("claude-code", "`claude`"),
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

    #[test]
    fn oauth_numbered_selections_resolve_to_provider_method_ids() {
        let options = vec![
            oauth::OAuthPromptOption {
                id: "browser".to_owned(),
                label: "Browser".to_owned(),
                description: String::new(),
            },
            oauth::OAuthPromptOption {
                id: "device_code".to_owned(),
                label: "Device code".to_owned(),
                description: String::new(),
            },
        ];
        assert_eq!(select_oauth_option("2", &options), "device_code");
        assert_eq!(select_oauth_option("browser", &options), "browser");
        assert_eq!(select_oauth_option("3", &options), "3");
    }
}
