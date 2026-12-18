//! Built-in model catalog, credential storage, and provider auth resolution.
//!
//! Ported from pi's `packages/coding-agent/src/core/model-registry.ts` and
//! `auth-storage.ts`, with GoshCoder's own additions: the embedded snapshot is
//! layered with the gateway integrations (OmniRoute's synchronized models and
//! Aperture's dedicated catalog and proxy routes) so they reach `/model`,
//! model resolution, and the request path exactly like a built-in provider.
//! The module uses the [`crate::llm`] model types and [`crate::config`] path
//! layout, and does not expose credentials through `Debug` or error messages.

use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    env,
    error::Error,
    ffi::OsStr,
    fmt,
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as DeError};
use serde_json::{Map, Value};

use crate::{aperture, bedrock, config, llm, oauth, omniroute};

const CATALOG_JSON: &str = include_str!("../data/catalog.json");
const CATALOG_EXTRA_JSON: &str = include_str!("../data/catalog_extra.json");
// Why each catalog_overrides.json entry exists (JSON carries no comments):
// - deepseek/deepseek-v4-pro.thinkingLevelMap: offers `low`, which GoshCoder's
//   earlier correction found DeepSeek accepting on V4 Pro as on Flash; pi
//   1.8.0 still maps `low` only for Flash. Revisit when pi changes it.
// - openai/gpt-5.6-{luna,sol,terra}.contextWindow: 1,050,000, the window
//   OpenAI serves; pi 1.8.0 lists 272,000 while pricing a long-context tier
//   above that size.
const CATALOG_OVERRIDES_JSON: &str = include_str!("../data/catalog_overrides.json");
// Models the provider has shut down, or that cannot work through the API and
// base URL the catalog gives them, each with why and the source: hidden from
// the picker and from resolution. `data/catalog_sources.md` lists where every
// override and retirement comes from.
const CATALOG_RETIRED_JSON: &str = include_str!("../data/catalog_retired.json");

const MAX_AUTH_FILE_BYTES: usize = 10 * 1024 * 1024;
const COMMAND_OUTPUT_LIMIT: usize = 1024 * 1024;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// How long a writer waits for another writer to release auth.json before
/// failing with [`CatalogError::CredentialLockTimeout`]. The lock is only held
/// across a single write, so waiting this long means the holder is wedged,
/// not busy.
const AUTH_LOCK_WAIT: Duration = Duration::from_secs(60);
const AUTH_LOCK_RETRY: Duration = Duration::from_millis(20);
const UTF8_BOM: &[u8] = b"\xEF\xBB\xBF";

/// Marker returned for credentials that the wire implementation must discover
/// itself (AWS profiles, IRSA, Google Application Default Credentials, etc.).
pub const AUTHENTICATED_SENTINEL: &str = "<authenticated>";

/// The api key sent on a request the Aperture gateway authenticates itself.
pub const APERTURE_PLACEHOLDER_KEY: &str = "-";

/// Process environment lookup used by config values and provider resolution.
///
/// Returning `None` and returning an empty value both mean that the variable
/// is unavailable. A cloneable closure keeps tests and embedders independent
/// from the host process environment.
pub type EnvironmentLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// File-existence lookup used for Vertex Application Default Credentials.
pub type FileExists = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// Returns an environment lookup backed by the current process.
pub fn process_environment() -> EnvironmentLookup {
    Arc::new(|name| env::var(name).ok())
}

fn default_file_exists(path: &Path) -> bool {
    path.is_file()
}

fn environment_value(lookup: &EnvironmentLookup, name: &str) -> Option<String> {
    lookup(name).filter(|value| !value.is_empty())
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Errors emitted by catalog loading, credential persistence, and resolution.
///
/// Variants intentionally identify configuration names and model references,
/// never credential values, command text, or resolved header values.
#[derive(Debug)]
pub enum CatalogError {
    EmbeddedCatalog(String),
    InvalidCredentialFile,
    InvalidCredentialField(&'static str),
    KnownCredentialFieldCannotBeExtra(String),
    CredentialFileTooLarge,
    CredentialSerialization,
    Io {
        operation: &'static str,
        source: io::Error,
    },
    MissingConfigValue {
        description: String,
        variables: Vec<String>,
    },
    CommandConfigValueFailed {
        description: String,
    },
    UnknownModel {
        reference: String,
        /// When the reference names a provider this version no longer has
        /// ([`removed_provider`]): that it was removed, and what the plan it
        /// signed in to is used with now.
        removed: Option<String>,
    },
    ProviderNotConfigured {
        provider_id: String,
    },
    /// The provider's credential is a subscription login GoshCoder no longer
    /// uses ([`Catalog::retired_login`]). `message` says where it is held
    /// and what to do; it names files and variables, never their values.
    RetiredLogin {
        provider_id: String,
        message: String,
    },
    NoConfiguredProvider {
        model_id: String,
    },
    AmbiguousModel {
        model_id: String,
        provider_ids: Vec<String>,
    },
    /// The login `auth.json` holds for the provider can no longer be used: it
    /// has expired, or holds no token. Nothing here renews one, and no key
    /// in the environment takes its place.
    StoredLoginExpired {
        provider_id: String,
    },
    CredentialLockTimeout {
        wait: Duration,
    },
    /// A request that named how it must be authenticated found the provider
    /// resolving some other way. Nothing was sent.
    AuthMechanismMismatch {
        provider_id: String,
        required: AuthMechanism,
        actual: Option<AuthMechanism>,
    },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmbeddedCatalog(message) => {
                write!(formatter, "catalog data is invalid: {message}")
            }
            Self::InvalidCredentialFile => write!(formatter, "failed to parse auth.json"),
            Self::InvalidCredentialField(field) => {
                write!(formatter, "credential field {field:?} has an invalid type")
            }
            Self::KnownCredentialFieldCannotBeExtra(field) => {
                write!(
                    formatter,
                    "{field:?} is a known credential field, not an extra"
                )
            }
            Self::CredentialFileTooLarge => write!(formatter, "auth.json exceeds 10 MiB"),
            Self::CredentialSerialization => write!(formatter, "failed to serialize auth.json"),
            Self::Io { operation, source } => write!(formatter, "failed to {operation}: {source}"),
            Self::MissingConfigValue {
                description,
                variables,
            } => match variables.as_slice() {
                [] => write!(formatter, "failed to resolve {description}"),
                [variable] => write!(
                    formatter,
                    "failed to resolve {description} from environment variable {variable}"
                ),
                _ => write!(
                    formatter,
                    "failed to resolve {description} from environment variables {}",
                    variables.join(", ")
                ),
            },
            Self::CommandConfigValueFailed { description } => {
                write!(
                    formatter,
                    "failed to resolve {description} from its shell command"
                )
            }
            Self::UnknownModel {
                reference,
                removed: None,
            } => write!(formatter, "unknown model {reference:?}"),
            Self::UnknownModel {
                reference,
                removed: Some(removed),
            } => write!(formatter, "unknown model {reference:?}. {removed}"),
            Self::ProviderNotConfigured { provider_id } => {
                // A coding agent GoshCoder runs has nothing to configure
                // here: it is there or it is not.
                match provider_definition(provider_id)
                    .filter(|definition| definition.auth_kind == AuthKind::Agent)
                {
                    Some(definition) => {
                        let program = crate::agents::program(provider_id);
                        let sign_in = crate::agents::sign_in_command(provider_id);
                        write!(
                            formatter,
                            "{} is not installed, or `{program}` is not on PATH. Install it, run `{sign_in}` once in a terminal and sign in there, then try again.",
                            definition.name
                        )
                    }
                    None => write!(
                        formatter,
                        "provider {provider_id:?} has no credentials configured"
                    ),
                }
            }
            Self::RetiredLogin {
                provider_id,
                message,
            } => write!(
                formatter,
                "provider {provider_id:?} has no credentials GoshCoder can use. {message}"
            ),
            Self::NoConfiguredProvider { model_id } => {
                write!(
                    formatter,
                    "no configured provider offers model {model_id:?}"
                )
            }
            Self::AmbiguousModel {
                model_id,
                provider_ids,
            } => write!(
                formatter,
                "model {model_id:?} is ambiguous; qualify it as one of {}",
                provider_ids.join(", ")
            ),
            Self::StoredLoginExpired { provider_id } => {
                // Only where GoshCoder has a sign-in can it be made again
                // here; any other login was another tool's to renew.
                let again = if oauth::login_flow(provider_id).is_some() {
                    format!("run `goshcoder auth login {provider_id}`")
                } else {
                    format!(
                        "sign in again with the tool that stored it, or run `goshcoder auth logout {provider_id}` and use an API key"
                    )
                };
                write!(
                    formatter,
                    "the login stored for {provider_id:?} has expired or holds no token, and GoshCoder cannot renew it; {again}"
                )
            }
            Self::CredentialLockTimeout { wait } => write!(
                formatter,
                "timed out after {}s waiting for another process to release auth.json",
                wait.as_secs()
            ),
            Self::AuthMechanismMismatch {
                provider_id,
                required,
                actual: Some(actual),
            } => write!(
                formatter,
                "provider {provider_id:?} was to be used through {}, but it now resolves to {}; nothing was sent",
                required.label(),
                actual.label()
            ),
            Self::AuthMechanismMismatch {
                provider_id,
                required,
                actual: None,
            } => write!(
                formatter,
                "provider {provider_id:?} was to be used through {}, but no such credential is available; nothing was sent",
                required.label()
            ),
        }
    }
}

impl Error for CatalogError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Where the credential a request carries comes from, and so who is billed
/// for it.
///
/// A caller that must not drift between these (the advisor, which may run on
/// a subscription while an API key for the same provider sits in the
/// environment) names the one it expects with
/// [`Catalog::resolve_model_requiring`]; resolution then fails instead of
/// quietly using another.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AuthMechanism {
    /// A login stored in `auth.json`: the account that was signed in to.
    OauthLogin,
    /// An API key saved in `auth.json`.
    StoredKey,
    /// A key or token read from an environment variable.
    Environment,
    /// A gateway (Aperture, OmniRoute) that supplies the upstream credential.
    Gateway,
    /// Ambient cloud credentials (the AWS chain, Google ADC).
    Ambient,
    /// A key handed to the resolver directly.
    Override,
    /// The sign-in of a coding agent GoshCoder drives, kept by that agent:
    /// GoshCoder never holds it.
    AgentLogin,
}

impl AuthMechanism {
    /// The value written to configuration files.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OauthLogin => "oauth-login",
            Self::StoredKey => "stored-key",
            Self::Environment => "environment",
            Self::Gateway => "gateway",
            Self::Ambient => "ambient",
            Self::Override => "override",
            Self::AgentLogin => "agent-login",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        [
            Self::OauthLogin,
            Self::StoredKey,
            Self::Environment,
            Self::Gateway,
            Self::Ambient,
            Self::Override,
            Self::AgentLogin,
        ]
        .into_iter()
        .find(|mechanism| mechanism.as_str() == value)
    }

    /// A short phrase for messages: "a stored login", "an environment key".
    pub const fn label(self) -> &'static str {
        match self {
            Self::OauthLogin => "a stored login (OAuth)",
            Self::StoredKey => "an API key saved in auth.json",
            Self::Environment => "a key from the environment",
            Self::Gateway => "a gateway",
            Self::Ambient => "ambient cloud credentials",
            Self::Override => "a directly supplied key",
            Self::AgentLogin => "the agent's own sign-in",
        }
    }
}

/// What [`Catalog::auth_overview`] found for one provider, without touching
/// the network.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AuthOverview {
    /// The mechanism an ordinary request would use right now.
    pub active: Option<AuthMechanism>,
    /// Credential environment variables that are set for the provider.
    pub environment: Vec<String>,
    /// Whether an environment key exists that a stored credential shadows,
    /// and that [`Catalog::resolve_model_requiring`] can be asked for.
    pub environment_shadowed: bool,
}

/// Selects how a provider's API key is found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthKind {
    /// A stored API key, then the first configured environment key.
    EnvKey,
    /// Anthropic's bearer-token and API-key environment conventions.
    Anthropic,
    /// Cloudflare Workers AI's API key plus account ID.
    CloudflareWorkersAi,
    /// Cloudflare AI Gateway's API key, account ID, and gateway ID.
    CloudflareAiGateway,
    /// Ambient AWS credentials consumed by the Bedrock wire protocol.
    AmbientBedrock,
    /// Google Cloud API key or Application Default Credentials.
    Vertex,
    /// Meta Model API key sent in an Authorization bearer header.
    MetaBearer,
    /// No credential of GoshCoder's: the provider is a coding agent
    /// installed on this computer, which signs in by itself and which
    /// GoshCoder drives ([`crate::agents`]). It is configured when the
    /// agent's program is found.
    Agent,
}

#[derive(Clone, Copy)]
struct ProviderDefinition {
    id: &'static str,
    name: &'static str,
    base_url: &'static str,
    key_name: &'static str,
    env_keys: &'static [&'static str],
    auth_kind: AuthKind,
    supports_oauth: bool,
}

/// Static provider metadata ported from the prior provider catalog.
///
/// The list is intentionally separate from the model JSON: a provider can be
/// known even when the generated snapshot has no built-in models for it.
const PROVIDER_DEFINITIONS: &[ProviderDefinition] = &[
    ProviderDefinition {
        id: "amazon-bedrock",
        name: "Amazon Bedrock",
        base_url: "",
        key_name: "AWS credentials or bearer token",
        env_keys: &[],
        auth_kind: AuthKind::AmbientBedrock,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "ant-ling",
        name: "Ant Ling",
        base_url: "https://api.ant-ling.com/v1",
        key_name: "Ant Ling API key",
        env_keys: &["ANT_LING_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "anthropic",
        name: "Anthropic",
        base_url: "https://api.anthropic.com",
        key_name: "Anthropic API key",
        env_keys: &[],
        auth_kind: AuthKind::Anthropic,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "aperture",
        name: "Aperture",
        base_url: "",
        key_name: "Aperture gateway",
        env_keys: &[],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "azure-openai-responses",
        name: "Azure OpenAI",
        base_url: "",
        key_name: "Azure OpenAI API key",
        env_keys: &["AZURE_OPENAI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "baseten",
        name: "Baseten",
        base_url: "https://inference.baseten.co/v1",
        key_name: "Baseten API key",
        env_keys: &["BASETEN_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "cerebras",
        name: "Cerebras",
        base_url: "https://api.cerebras.ai/v1",
        key_name: "Cerebras API key",
        env_keys: &["CEREBRAS_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "cloudflare-ai-gateway",
        name: "Cloudflare AI Gateway",
        base_url: "",
        key_name: "Cloudflare API key",
        env_keys: &[],
        auth_kind: AuthKind::CloudflareAiGateway,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "cloudflare-workers-ai",
        name: "Cloudflare Workers AI",
        base_url: "",
        key_name: "Cloudflare API key",
        env_keys: &[],
        auth_kind: AuthKind::CloudflareWorkersAi,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "deepseek",
        name: "DeepSeek",
        base_url: "https://api.deepseek.com",
        key_name: "DeepSeek API key",
        env_keys: &["DEEPSEEK_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "fireworks",
        name: "Fireworks",
        base_url: "https://api.fireworks.ai/inference",
        key_name: "Fireworks API key",
        env_keys: &["FIREWORKS_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "google",
        name: "Google",
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        key_name: "Gemini API key",
        env_keys: &["GEMINI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "google-vertex",
        name: "Google Vertex AI",
        base_url: "",
        key_name: "Google Cloud credentials",
        env_keys: &[],
        auth_kind: AuthKind::Vertex,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "groq",
        name: "Groq",
        base_url: "https://api.groq.com/openai/v1",
        key_name: "Groq API key",
        env_keys: &["GROQ_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "huggingface",
        name: "Hugging Face",
        base_url: "https://router.huggingface.co/v1",
        key_name: "Hugging Face token",
        env_keys: &["HF_TOKEN"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "kimi-coding",
        name: "Kimi For Coding",
        base_url: "https://api.kimi.com/coding/v1",
        key_name: "Kimi API key",
        env_keys: &["KIMI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "meta",
        name: "Meta",
        base_url: "https://api.meta.ai/v1",
        key_name: "Meta Model API key",
        env_keys: &["META_API_KEY"],
        auth_kind: AuthKind::MetaBearer,
        supports_oauth: false,
    },
    // A coding agent on this computer, driven over the interface its vendor
    // documents for that. `env_keys` are not credentials GoshCoder sends:
    // they are the variables that make the agent bill an API key instead of
    // its own sign-in, so the choice can be shown and pinned.
    ProviderDefinition {
        id: crate::agents_muse::PROVIDER_ID,
        name: "Muse Code",
        base_url: "agent:muse",
        key_name: "",
        env_keys: &[crate::agents_muse::API_KEY_ENVIRONMENT],
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // Antigravity bills an API key only when its own settings say so
    // (`modelProvider`), never because a variable is set, so there is no
    // variable here to show.
    ProviderDefinition {
        id: crate::agents_acp::PROVIDER_ID,
        name: "Antigravity",
        base_url: "agent:agy",
        key_name: "",
        env_keys: &[],
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // The app server uses whichever sign-in Codex has stored, a ChatGPT
    // plan or an API key; no variable changes that, and the driver says so
    // when it is a key.
    ProviderDefinition {
        id: crate::agents_codex::PROVIDER_ID,
        name: "Codex",
        base_url: "agent:codex",
        key_name: "",
        env_keys: &[],
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // GitHub Copilot CLI uses a GitHub token from the environment in place
    // of the account it is signed in to, and a model provider of the
    // user's own when one is configured. GoshCoder sets none of these and
    // passes the environment on as it is.
    ProviderDefinition {
        id: crate::agents_acp::COPILOT_PROVIDER_ID,
        name: "GitHub Copilot CLI",
        base_url: "agent:copilot",
        key_name: "",
        env_keys: &crate::agents_acp::COPILOT_BILLING_ENVIRONMENT,
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // Kiro uses its stored sign-in before `KIRO_API_KEY`, and a key spends
    // the same subscription's credits, so no variable changes who pays.
    ProviderDefinition {
        id: crate::agents_acp::KIRO_PROVIDER_ID,
        name: "Kiro",
        base_url: "agent:kiro",
        key_name: "",
        env_keys: &[],
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // Kimi Code CLI uses a model the environment names, with its key, in
    // place of the account it is signed in to.
    ProviderDefinition {
        id: crate::agents_acp::KIMI_PROVIDER_ID,
        name: "Kimi Code CLI",
        base_url: "agent:kimi",
        key_name: "",
        env_keys: &crate::agents_acp::KIMI_BILLING_ENVIRONMENT,
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // Mistral Vibe uses a key in the environment before the one it was set
    // up with.
    ProviderDefinition {
        id: crate::agents_acp::VIBE_PROVIDER_ID,
        name: "Mistral Vibe",
        base_url: "agent:vibe",
        key_name: "",
        env_keys: &crate::agents_acp::VIBE_BILLING_ENVIRONMENT,
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // OpenCode pays through whichever provider the user connected in it,
    // and "a saved account takes precedence over an environment
    // connection": there is no one variable to show.
    ProviderDefinition {
        id: crate::agents_acp::OPENCODE_PROVIDER_ID,
        name: "OpenCode",
        base_url: "agent:opencode",
        key_name: "",
        env_keys: &[],
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // Grok Build uses `XAI_API_KEY` only when it is not signed in, so the
    // variable being set does not say who pays.
    ProviderDefinition {
        id: crate::agents_acp::GROK_PROVIDER_ID,
        name: "Grok Build",
        base_url: "agent:grok",
        key_name: "",
        env_keys: &[],
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // Devin's protocol server uses this key's account before the one it is
    // signed in to.
    ProviderDefinition {
        id: crate::agents_acp::DEVIN_PROVIDER_ID,
        name: "Devin",
        base_url: "agent:devin",
        key_name: "",
        env_keys: &crate::agents_acp::DEVIN_BILLING_ENVIRONMENT,
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    // GoshCoder runs the user's own Claude Code. In a non-interactive run
    // these variables make it bill something other than the account it is
    // signed in to, and GoshCoder passes the environment on as it is.
    ProviderDefinition {
        id: crate::agents_claude::PROVIDER_ID,
        name: "Claude Code",
        base_url: "agent:claude",
        key_name: "",
        env_keys: &crate::agents_claude::BILLING_ENVIRONMENT,
        auth_kind: AuthKind::Agent,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "minimax",
        name: "MiniMax",
        base_url: "https://api.minimax.io/anthropic",
        key_name: "MiniMax API key",
        env_keys: &["MINIMAX_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "minimax-cn",
        name: "MiniMax CN",
        base_url: "https://api.minimaxi.com/anthropic",
        key_name: "MiniMax CN API key",
        env_keys: &["MINIMAX_CN_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "mistral",
        name: "Mistral",
        base_url: "https://api.mistral.ai",
        key_name: "Mistral API key",
        env_keys: &["MISTRAL_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "moonshotai",
        name: "Moonshot AI",
        base_url: "https://api.moonshot.ai/v1",
        key_name: "Moonshot AI API key",
        env_keys: &["MOONSHOT_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "moonshotai-cn",
        name: "Moonshot AI CN",
        base_url: "https://api.moonshot.cn/v1",
        key_name: "Moonshot AI API key",
        env_keys: &["MOONSHOT_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "nvidia",
        name: "NVIDIA",
        base_url: "https://integrate.api.nvidia.com/v1",
        key_name: "NVIDIA API key",
        env_keys: &["NVIDIA_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "openai",
        name: "OpenAI",
        base_url: "https://api.openai.com/v1",
        key_name: "OpenAI API key",
        env_keys: &["OPENAI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "opencode",
        name: "OpenCode Zen",
        base_url: "",
        key_name: "OpenCode API key",
        env_keys: &["OPENCODE_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "opencode-go",
        name: "OpenCode Go",
        base_url: "",
        key_name: "OpenCode API key",
        env_keys: &["OPENCODE_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "openrouter",
        name: "OpenRouter",
        base_url: "https://openrouter.ai/api/v1",
        key_name: "OpenRouter API key",
        env_keys: &["OPENROUTER_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: true,
    },
    ProviderDefinition {
        id: "omni",
        name: "OmniRoute",
        base_url: "http://127.0.0.1:20128/v1",
        key_name: "OmniRoute API key",
        env_keys: &["OMNIROUTE_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "qwen-token-plan",
        name: "Qwen Token Plan Team",
        base_url: "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1",
        key_name: "Qwen Token Plan Team API key",
        // pi's per-plan variable first, then the region variable both plans
        // used to share (env-api-keys.ts).
        env_keys: &["QWEN_TOKEN_PLAN_TEAM_API_KEY", "QWEN_TOKEN_PLAN_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "qwen-token-plan-cn",
        name: "Qwen Token Plan Team CN",
        base_url: "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1",
        key_name: "Qwen Token Plan Team CN API key",
        env_keys: &[
            "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
            "QWEN_TOKEN_PLAN_CN_API_KEY",
        ],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "qwen-token-plan-individual",
        name: "Qwen Token Plan Individual",
        base_url: "https://token-plan.maas.qwencloudapi.com/compatible-mode/v1",
        key_name: "Qwen Token Plan Individual API key",
        env_keys: &[
            "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
            "QWEN_TOKEN_PLAN_API_KEY",
        ],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "qwen-token-plan-individual-cn",
        name: "Qwen Token Plan Individual CN",
        base_url: "https://token-plan.maas.qianwenaiapi.com/compatible-mode/v1",
        key_name: "Qwen Token Plan Individual CN API key",
        env_keys: &[
            "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
            "QWEN_TOKEN_PLAN_CN_API_KEY",
        ],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "radius",
        name: "Radius",
        base_url: "",
        key_name: "Radius API key",
        env_keys: &["RADIUS_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: true,
    },
    ProviderDefinition {
        id: "together",
        name: "Together",
        base_url: "https://api.together.ai/v1",
        key_name: "Together API key",
        env_keys: &["TOGETHER_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "typesafe",
        name: "TypeSafe",
        base_url: "https://api.typesafe.ai",
        key_name: "TypeSafe API key",
        env_keys: &["TYPESAFE_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "vercel-ai-gateway",
        name: "Vercel AI Gateway",
        base_url: "https://ai-gateway.vercel.sh",
        key_name: "Vercel AI Gateway API key",
        env_keys: &["AI_GATEWAY_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "xai",
        name: "xAI",
        base_url: "https://api.x.ai/v1",
        key_name: "xAI API key",
        env_keys: &["XAI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "xiaomi",
        name: "Xiaomi",
        base_url: "https://api.xiaomimimo.com/v1",
        key_name: "Xiaomi API key",
        env_keys: &["XIAOMI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "xiaomi-token-plan-ams",
        name: "Xiaomi Token Plan AMS",
        base_url: "https://token-plan-ams.xiaomimimo.com/v1",
        key_name: "Xiaomi Token Plan AMS API key",
        env_keys: &["XIAOMI_TOKEN_PLAN_AMS_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "xiaomi-token-plan-cn",
        name: "Xiaomi Token Plan CN",
        base_url: "https://token-plan-cn.xiaomimimo.com/v1",
        key_name: "Xiaomi Token Plan CN API key",
        env_keys: &["XIAOMI_TOKEN_PLAN_CN_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "xiaomi-token-plan-sgp",
        name: "Xiaomi Token Plan SGP",
        base_url: "https://token-plan-sgp.xiaomimimo.com/v1",
        key_name: "Xiaomi Token Plan SGP API key",
        env_keys: &["XIAOMI_TOKEN_PLAN_SGP_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "zai",
        name: "Z.AI",
        base_url: "https://api.z.ai/api/coding/paas/v4",
        key_name: "Z.AI API key",
        env_keys: &["ZAI_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
    ProviderDefinition {
        id: "zai-coding-cn",
        name: "Z.AI Coding CN",
        base_url: "https://open.bigmodel.cn/api/coding/paas/v4",
        key_name: "Z.AI Coding CN API key",
        env_keys: &["ZAI_CODING_CN_API_KEY"],
        auth_kind: AuthKind::EnvKey,
        supports_oauth: false,
    },
];

fn provider_definition(id: &str) -> Option<&'static ProviderDefinition> {
    PROVIDER_DEFINITIONS
        .iter()
        .find(|definition| definition.id == id)
}

/// What every Claude subscription token carries, wherever it is held; an
/// Anthropic API key starts `sk-ant-api`.
const CLAUDE_SUBSCRIPTION_TOKEN_MARK: &str = "sk-ant-oat";
/// The variable that holds a Claude subscription token and nothing else.
const CLAUDE_SUBSCRIPTION_TOKEN_VARIABLE: &str = "ANTHROPIC_OAUTH_TOKEN";
/// Anthropic's credential variables, in the order resolution reads them: the
/// first one set is the one a request uses.
const ANTHROPIC_ENVIRONMENT: [&str; 3] = [
    "ANTHROPIC_AUTH_TOKEN",
    CLAUDE_SUBSCRIPTION_TOKEN_VARIABLE,
    "ANTHROPIC_API_KEY",
];

/// A subscription sign-in GoshCoder performed until the release in `since`
/// and no longer does.
///
/// What such a sign-in left behind (a login in `auth.json`, a token in a
/// variable or saved as a key) is not sent anywhere. It still owns its
/// provider: resolution stops at it and reports no credential, instead of
/// going on to an API key further down the order, because that would move a
/// user from a plan they pay for to per-use billing without their having
/// asked. [`Catalog::retired_login`] tells them what to do instead. Nothing
/// here removes or rewrites the credential, which another tool may be using.
struct RetiredLogin {
    provider_id: &'static str,
    /// The release that stopped signing in.
    since: &'static str,
    /// The stored login, as its sentence begins.
    login: &'static str,
    /// A token of that sign-in held as a key, as its sentence begins.
    token: &'static str,
    /// What GoshCoder used to sign in to.
    signed_in_to: &'static str,
    /// What the user has there, as the object of "to use".
    plan: &'static str,
    /// The vendor's own agent, which GoshCoder runs, and its model reference.
    agent: &'static str,
    agent_model: &'static str,
    /// What an API key of the provider reaches, as the object of "to use".
    key_route: &'static str,
    /// Whether such a key is billed per use, where the sign-in was a plan.
    key_billed_per_use: bool,
    api_key_variable: &'static str,
    /// What marks a key value as a token of the sign-in.
    token_mark: Option<&'static str>,
    /// A variable that holds such a token whatever its value.
    token_variable: Option<&'static str>,
}

const RETIRED_LOGINS: &[RetiredLogin] = &[
    RetiredLogin {
        provider_id: "anthropic",
        since: "1.3.0",
        login: "The Claude subscription login",
        token: "The Claude subscription token",
        signed_in_to: "a Claude Pro/Max subscription",
        plan: "the plan",
        agent: "Claude Code",
        agent_model: "claude-code/default",
        key_route: "the Anthropic API",
        key_billed_per_use: true,
        api_key_variable: "ANTHROPIC_API_KEY",
        token_mark: Some(CLAUDE_SUBSCRIPTION_TOKEN_MARK),
        token_variable: Some(CLAUDE_SUBSCRIPTION_TOKEN_VARIABLE),
    },
    RetiredLogin {
        provider_id: "meta",
        since: "1.3.0",
        login: "The Meta login",
        token: "The Meta login token",
        signed_in_to: "a Meta account",
        plan: "a Muse Code subscription",
        agent: "Muse Code",
        agent_model: "muse-code/default",
        key_route: "the Meta Model API",
        key_billed_per_use: true,
        api_key_variable: "META_API_KEY",
        token_mark: None,
        token_variable: None,
    },
    RetiredLogin {
        provider_id: "xai",
        since: "2.0.0",
        login: "The Grok subscription login",
        token: "The Grok subscription token",
        signed_in_to: "a Grok subscription",
        plan: "the plan",
        agent: "Grok Build",
        agent_model: "grok-build/default",
        key_route: "the xAI API",
        key_billed_per_use: true,
        api_key_variable: "XAI_API_KEY",
        token_mark: None,
        token_variable: None,
    },
    // A Kimi Code API key belongs to the same membership as the sign-in
    // did: it is not billed per use.
    RetiredLogin {
        provider_id: "kimi-coding",
        since: "2.0.0",
        login: "The Kimi Code login",
        token: "The Kimi Code login token",
        signed_in_to: "a Kimi Code plan",
        plan: "the plan",
        agent: "Kimi Code CLI",
        agent_model: "kimi-cli/default",
        key_route: "a Kimi Code API key",
        key_billed_per_use: false,
        api_key_variable: "KIMI_API_KEY",
        token_mark: None,
        token_variable: None,
    },
];

/// Where a credential of a [`RetiredLogin`] is held.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RetiredHolder {
    /// An OAuth entry in `auth.json`.
    StoredLogin,
    /// A token saved in `auth.json` as though it were an API key.
    StoredKey,
    /// A token in an environment variable.
    Variable(&'static str),
}

impl RetiredLogin {
    fn of(provider_id: &str) -> Option<&'static Self> {
        RETIRED_LOGINS
            .iter()
            .find(|retired| retired.provider_id == provider_id)
    }

    /// Whether a key value is a token of this sign-in rather than an API key.
    fn is_token(&self, key: &str) -> bool {
        self.token_mark.is_some_and(|mark| key.contains(mark))
    }

    /// Whether a variable holds a token of this sign-in.
    fn holds_token(&self, variable: &str, value: &str) -> bool {
        self.token_variable == Some(variable) || self.is_token(value)
    }

    /// That there is no sign-in now, and where the plan is used instead.
    fn no_sign_in(&self) -> String {
        format!(
            "as of {} GoshCoder no longer signs in to {}. To use {}, install {} and run GoshCoder with `-m {}`.",
            self.since, self.signed_in_to, self.plan, self.agent, self.agent_model,
        )
    }

    /// The whole explanation for a credential held in `holder`.
    fn message(&self, holder: RetiredHolder) -> String {
        let provider = self.provider_id;
        let variable = self.api_key_variable;
        let held = match holder {
            RetiredHolder::StoredLogin => format!("{} stored in auth.json", self.login),
            RetiredHolder::StoredKey => format!("{} stored as a key in auth.json", self.token),
            RetiredHolder::Variable(name) => format!("{} in {name}", self.token),
        };
        let switch = match holder {
            RetiredHolder::StoredLogin | RetiredHolder::StoredKey => format!(
                "run `goshcoder auth logout {provider}`, then set {variable} or run `goshcoder auth set {provider}`"
            ),
            RetiredHolder::Variable(name) if name == variable => format!(
                "put an API key in {variable} instead, or unset it and run `goshcoder auth set {provider}`"
            ),
            RetiredHolder::Variable(name) => {
                format!("unset {name}, then set {variable} or run `goshcoder auth set {provider}`")
            }
        };
        let billed = if self.key_billed_per_use {
            ", which is billed per use"
        } else {
            ""
        };
        format!(
            "{held} is not used: {} To use {} instead{billed}, {switch}.",
            self.no_sign_in(),
            self.key_route,
        )
    }
}

/// For a provider GoshCoder used to sign in to: that it no longer does, and
/// where the plan is used instead. `None` for every other provider.
pub fn retired_sign_in(provider_id: &str) -> Option<String> {
    RetiredLogin::of(provider_id).map(RetiredLogin::no_sign_in)
}

/// For a provider GoshCoder used to sign in to: whether an API key for it
/// is billed per use, which the plan was not. `None` for every other
/// provider.
pub fn retired_key_billed_per_use(provider_id: &str) -> Option<bool> {
    RetiredLogin::of(provider_id).map(|retired| retired.key_billed_per_use)
}

/// A provider an earlier release had and this one does not: it existed only
/// to sign in to a subscription as the vendor's own program, which is now
/// run instead.
///
/// Nothing of such a provider is left but its name, which old settings,
/// saved sessions and `auth.json` entries still carry. A model reference on
/// it is an unknown model, and a stored credential for it is neither read
/// nor removed (`goshcoder auth logout` removes it); [`removed_provider`]
/// is what tells the user where the plan went.
struct RemovedProvider {
    id: &'static str,
    /// The release that removed it.
    since: &'static str,
    /// What it signed in to.
    signed_in_to: &'static str,
    /// The vendor's own agent, which GoshCoder runs, and its model reference.
    agent: &'static str,
    agent_model: &'static str,
}

const REMOVED_PROVIDERS: &[RemovedProvider] = &[
    RemovedProvider {
        id: "meta-muse",
        since: "1.2.0",
        signed_in_to: "a Muse Code subscription",
        agent: "Muse Code",
        agent_model: "muse-code/default",
    },
    RemovedProvider {
        id: "grok-cli",
        since: "1.3.0",
        signed_in_to: "a Grok subscription",
        agent: "Grok Build",
        agent_model: "grok-build/default",
    },
    RemovedProvider {
        id: "openai-codex",
        since: "2.0.0",
        signed_in_to: "a ChatGPT plan",
        agent: "Codex",
        agent_model: "codex-cli/default",
    },
    RemovedProvider {
        id: "github-copilot",
        since: "2.0.0",
        signed_in_to: "a GitHub Copilot plan",
        agent: "GitHub Copilot CLI",
        agent_model: "copilot-cli/default",
    },
];

impl RemovedProvider {
    fn of(provider_id: &str) -> Option<&'static Self> {
        REMOVED_PROVIDERS
            .iter()
            .find(|removed| removed.id == provider_id)
    }

    fn message(&self) -> String {
        format!(
            "The {} provider was removed in {}: GoshCoder no longer signs in to {}. To use the plan, install {} and run GoshCoder with `-m {}`.",
            self.id, self.since, self.signed_in_to, self.agent, self.agent_model,
        )
    }
}

/// For a provider an earlier release had and this one does not: that it was
/// removed and in which release, and how the plan it signed in to is used
/// now. `None` for every other name, known or not.
pub fn removed_provider(provider_id: &str) -> Option<String> {
    RemovedProvider::of(provider_id).map(RemovedProvider::message)
}

/// A provider and its catalog models. Model accessors always return copies.
#[derive(Clone, Debug)]
pub struct Provider {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub key_name: String,
    pub env_keys: Vec<String>,
    pub auth_kind: AuthKind,
    pub supports_oauth: bool,
    models: Vec<llm::Model>,
    raw_compat: BTreeMap<String, Value>,
}

impl Provider {
    /// Returns independent copies of the provider's models, ordered by ID.
    pub fn models(&self) -> Vec<llm::Model> {
        self.models.clone()
    }

    /// Returns an independent copy of one model.
    pub fn model(&self, id: &str) -> Option<llm::Model> {
        self.models.iter().find(|model| model.id == id).cloned()
    }

    /// Returns raw `compat` metadata, including protocol-specific fields that
    /// are not otherwise interpreted by `llm::Model`.
    pub fn raw_compat(&self, model_id: &str) -> Option<Value> {
        self.raw_compat.get(model_id).cloned()
    }
}

type RawModel = Map<String, Value>;
type RawCatalog = BTreeMap<String, BTreeMap<String, RawModel>>;

#[derive(Clone)]
struct BuiltinData {
    models: BTreeMap<String, BTreeMap<String, llm::Model>>,
    raw_compat: BTreeMap<String, BTreeMap<String, Value>>,
}

static BUILTIN_DATA: OnceLock<Result<BuiltinData, String>> = OnceLock::new();

fn builtin_data() -> Result<&'static BuiltinData, CatalogError> {
    let cached = BUILTIN_DATA.get_or_init(|| {
        merge_catalog_documents(
            CATALOG_JSON,
            CATALOG_EXTRA_JSON,
            CATALOG_OVERRIDES_JSON,
            CATALOG_RETIRED_JSON,
        )
        .map_err(|error| error.to_string())
    });
    cached
        .as_ref()
        .map_err(|message| CatalogError::EmbeddedCatalog(message.clone()))
}

fn parse_raw_catalog(document: &str, description: &str) -> Result<RawCatalog, CatalogError> {
    serde_json::from_str(document).map_err(|_| {
        CatalogError::EmbeddedCatalog(format!("could not parse {description} as a model catalog"))
    })
}

/// Merges generated catalog data, hand-maintained extras, and field overrides.
///
/// All maps are ordered maps, and override fields are sorted explicitly, so
/// results do not depend on JSON object iteration order. Generated models win
/// over duplicate extra models; an override may only target a generated model
/// and may not rewrite its `id` or `provider` identity.
///
/// The generated catalog is pi's, and pi still has the providers in
/// [`REMOVED_PROVIDERS`]: their models are dropped here, whole, so that a
/// regenerated `catalog.json` cannot bring one back. The hand-maintained
/// files may not name such a provider at all.
fn merge_catalog_documents(
    generated_json: &str,
    extras_json: &str,
    overrides_json: &str,
    retired_json: &str,
) -> Result<BuiltinData, CatalogError> {
    let mut generated = parse_raw_catalog(generated_json, "catalog.json")?;
    generated.retain(|provider_id, _| RemovedProvider::of(provider_id).is_none());
    let overrides = parse_raw_catalog(overrides_json, "catalog_overrides.json")?;

    for (provider_id, provider_overrides) in overrides {
        let Some(provider_models) = generated.get_mut(&provider_id) else {
            return Err(CatalogError::EmbeddedCatalog(format!(
                "catalog_overrides.json targets unknown provider {provider_id:?}"
            )));
        };

        for (model_id, patch) in provider_overrides {
            let Some(model) = provider_models.get_mut(&model_id) else {
                return Err(CatalogError::EmbeddedCatalog(format!(
                    "catalog_overrides.json targets unknown model {provider_id}/{model_id}"
                )));
            };

            let mut fields: Vec<_> = patch.into_iter().collect();
            fields.sort_by(|left, right| left.0.cmp(&right.0));
            for (field, value) in fields {
                if field == "id" || field == "provider" {
                    return Err(CatalogError::EmbeddedCatalog(format!(
                        "catalog_overrides.json cannot override {field:?}"
                    )));
                }
                model.insert(field, value);
            }
        }
    }

    let extras = parse_raw_catalog(extras_json, "catalog_extra.json")?;
    for (provider_id, provider_extras) in extras {
        if RemovedProvider::of(&provider_id).is_some() {
            return Err(CatalogError::EmbeddedCatalog(format!(
                "catalog_extra.json lists models for removed provider {provider_id:?}"
            )));
        }
        let target = generated.entry(provider_id).or_default();
        for (model_id, model) in provider_extras {
            // Extras exist only for models absent from the generated source.
            // `or_insert` deliberately makes generated data authoritative.
            target.entry(model_id).or_insert(model);
        }
    }

    // A retirement must name a model that exists, so a stale entry (pi
    // dropped the model, an id was mistyped) fails the build's tests rather
    // than silently doing nothing.
    let retired: BTreeMap<String, BTreeMap<String, String>> = serde_json::from_str(retired_json)
        .map_err(|_| {
            CatalogError::EmbeddedCatalog("could not parse catalog_retired.json".to_owned())
        })?;
    for (provider_id, models) in retired {
        for model_id in models.keys() {
            let removed = generated
                .get_mut(&provider_id)
                .and_then(|provider_models| provider_models.remove(model_id));
            if removed.is_none() {
                return Err(CatalogError::EmbeddedCatalog(format!(
                    "catalog_retired.json names unknown model {provider_id}/{model_id}"
                )));
            }
        }
    }

    let mut models = BTreeMap::new();
    let mut raw_compat = BTreeMap::new();
    for (provider_id, provider_models) in generated {
        let mut decoded_models = BTreeMap::new();
        let mut provider_compat = BTreeMap::new();
        for (model_id, object) in provider_models {
            let compat = object
                .get("compat")
                .filter(|value| !value.is_null())
                .cloned();
            let model: llm::Model =
                serde_json::from_value(Value::Object(object)).map_err(|_| {
                    CatalogError::EmbeddedCatalog(format!(
                        "model {provider_id}/{model_id} has an invalid llm::Model shape"
                    ))
                })?;
            if model.id != model_id || model.provider != provider_id {
                return Err(CatalogError::EmbeddedCatalog(format!(
                    "model {provider_id}/{model_id} does not match its catalog identity"
                )));
            }
            if let Some(compat) = compat {
                provider_compat.insert(model_id.clone(), compat);
            }
            decoded_models.insert(model_id, model);
        }
        if !provider_compat.is_empty() {
            raw_compat.insert(provider_id.clone(), provider_compat);
        }
        models.insert(provider_id, decoded_models);
    }

    Ok(BuiltinData { models, raw_compat })
}

#[derive(Clone, Eq, PartialEq, Debug)]
pub enum CredentialKind {
    ApiKey,
    OAuth,
    /// Preserved so a newer producer's auth.json does not lose its type.
    Other(String),
}

impl CredentialKind {
    fn from_json_type(value: &str) -> Self {
        match value {
            "api_key" => Self::ApiKey,
            "oauth" => Self::OAuth,
            other => Self::Other(other.to_owned()),
        }
    }

    /// The interoperable `auth.json` value.
    pub fn as_str(&self) -> &str {
        match self {
            Self::ApiKey => "api_key",
            Self::OAuth => "oauth",
            Self::Other(value) => value,
        }
    }
}

/// One `auth.json` credential.
///
/// This type intentionally does not implement `Debug` or `Display`: its key,
/// OAuth tokens, environment values, and extension fields are sensitive.
#[derive(Clone, Eq, PartialEq)]
pub struct Credential {
    kind: CredentialKind,
    key: String,
    environment: BTreeMap<String, String>,
    refresh: String,
    access: String,
    expires_at_ms: i64,
    extra: BTreeMap<String, Value>,
}

impl Credential {
    /// Creates an API-key credential. The key may be a literal, `$ENV`
    /// template, or `!command` config value.
    pub fn api_key(key: impl Into<String>) -> Self {
        Self {
            kind: CredentialKind::ApiKey,
            key: key.into(),
            environment: BTreeMap::new(),
            refresh: String::new(),
            access: String::new(),
            expires_at_ms: 0,
            extra: BTreeMap::new(),
        }
    }

    /// Creates a login credential: what a sign-in stores. The one sign-in
    /// GoshCoder performs lives in [`crate::oauth`], which also says what a
    /// stored login is worth to a request; [`Catalog::resolve_auth`] asks it.
    pub fn oauth(
        access: impl Into<String>,
        refresh: impl Into<String>,
        expires_at_ms: i64,
    ) -> Self {
        Self {
            kind: CredentialKind::OAuth,
            key: String::new(),
            environment: BTreeMap::new(),
            refresh: refresh.into(),
            access: access.into(),
            expires_at_ms,
            extra: BTreeMap::new(),
        }
    }

    /// Creates a forward-compatible credential of an unknown type.
    pub fn other(kind: impl Into<String>) -> Self {
        Self {
            kind: CredentialKind::Other(kind.into()),
            key: String::new(),
            environment: BTreeMap::new(),
            refresh: String::new(),
            access: String::new(),
            expires_at_ms: 0,
            extra: BTreeMap::new(),
        }
    }

    pub fn kind(&self) -> &CredentialKind {
        &self.kind
    }

    /// Returns the stored key or resolved API key. Callers must treat it as a
    /// secret and avoid logging it.
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn set_key(&mut self, key: impl Into<String>) {
        self.key = key.into();
    }

    /// Provider-scoped values used by config-value templates and selected
    /// auth strategies. Values are sensitive when used as credentials.
    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    pub fn set_environment(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.environment.insert(name.into(), value.into());
    }

    pub fn remove_environment(&mut self, name: &str) -> Option<String> {
        self.environment.remove(name)
    }

    /// OAuth refresh token, retained for interoperability but never emitted by
    /// this module's auth resolver.
    pub fn refresh(&self) -> &str {
        &self.refresh
    }

    /// OAuth access token, retained for interoperability but never emitted by
    /// this module's auth resolver.
    pub fn access(&self) -> &str {
        &self.access
    }

    pub fn expires_at_ms(&self) -> i64 {
        self.expires_at_ms
    }

    /// Returns an unknown provider-specific field without coercing its JSON
    /// type. Such fields round-trip through auth.json unchanged.
    pub fn extra(&self, name: &str) -> Option<&Value> {
        self.extra.get(name)
    }

    pub fn extra_string(&self, name: &str) -> Option<&str> {
        self.extra(name).and_then(Value::as_str)
    }

    /// Sets a provider-specific field. Known auth.json fields are rejected so
    /// they cannot be shadowed or serialized ambiguously.
    pub fn set_extra(&mut self, name: impl Into<String>, value: Value) -> Result<(), CatalogError> {
        let name = name.into();
        if is_known_credential_field(&name) {
            return Err(CatalogError::KnownCredentialFieldCannotBeExtra(name));
        }
        self.extra.insert(name, value);
        Ok(())
    }

    pub fn remove_extra(&mut self, name: &str) -> Option<Value> {
        self.extra.remove(name)
    }
}

fn is_known_credential_field(name: &str) -> bool {
    matches!(
        name,
        "type" | "key" | "env" | "refresh" | "access" | "expires"
    )
}

fn credential_string(
    object: &Map<String, Value>,
    name: &'static str,
) -> Result<String, CatalogError> {
    match object.get(name) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(CatalogError::InvalidCredentialField(name)),
    }
}

fn credential_environment(
    object: &Map<String, Value>,
) -> Result<BTreeMap<String, String>, CatalogError> {
    let Some(value) = object.get("env") else {
        return Ok(BTreeMap::new());
    };
    let Value::Object(values) = value else {
        if value.is_null() {
            return Ok(BTreeMap::new());
        }
        return Err(CatalogError::InvalidCredentialField("env"));
    };

    let mut environment = BTreeMap::new();
    for (name, value) in values {
        let Some(value) = value.as_str() else {
            return Err(CatalogError::InvalidCredentialField("env"));
        };
        environment.insert(name.clone(), value.to_owned());
    }
    Ok(environment)
}

fn credential_expiry(object: &Map<String, Value>) -> Result<i64, CatalogError> {
    match object.get("expires") {
        None | Some(Value::Null) => Ok(0),
        // pi stores `Date.now()` arithmetic, which JSON may carry as a float
        // such as `1.7e12`; the value is a millisecond timestamp either way.
        Some(Value::Number(value)) => value
            .as_i64()
            .or_else(|| value.as_f64().map(|millis| millis as i64))
            .ok_or(CatalogError::InvalidCredentialField("expires")),
        Some(_) => Err(CatalogError::InvalidCredentialField("expires")),
    }
}

impl<'de> Deserialize<'de> for Credential {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let object = Map::<String, Value>::deserialize(deserializer)?;
        let kind = object
            .get("type")
            .and_then(Value::as_str)
            .map(CredentialKind::from_json_type)
            .ok_or_else(|| D::Error::custom("credential field \"type\" has an invalid type"))?;
        if let CredentialKind::Other(_) = kind {
            // A newer producer's credential type gives the known field names
            // meanings this build cannot interpret. Keeping everything except
            // `type` verbatim means a read-modify-write of some other provider
            // cannot strip this entry's tokens.
            let extra = object
                .into_iter()
                .filter(|(name, _)| name != "type")
                .collect();
            return Ok(Self {
                kind,
                key: String::new(),
                environment: BTreeMap::new(),
                refresh: String::new(),
                access: String::new(),
                expires_at_ms: 0,
                extra,
            });
        }
        let key = credential_string(&object, "key").map_err(D::Error::custom)?;
        let environment = credential_environment(&object).map_err(D::Error::custom)?;
        let refresh = credential_string(&object, "refresh").map_err(D::Error::custom)?;
        let access = credential_string(&object, "access").map_err(D::Error::custom)?;
        let expires_at_ms = credential_expiry(&object).map_err(D::Error::custom)?;
        let extra = object
            .into_iter()
            .filter(|(name, _)| !is_known_credential_field(name))
            .collect();

        Ok(Self {
            kind,
            key,
            environment,
            refresh,
            access,
            expires_at_ms,
            extra,
        })
    }
}

impl Serialize for Credential {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut object = Map::new();
        for (name, value) in &self.extra {
            object.insert(name.clone(), value.clone());
        }
        object.insert(
            "type".to_owned(),
            Value::String(self.kind.as_str().to_owned()),
        );
        if !self.key.is_empty() {
            object.insert("key".to_owned(), Value::String(self.key.clone()));
        }
        if !self.environment.is_empty() {
            object.insert(
                "env".to_owned(),
                serde_json::to_value(&self.environment).map_err(serde::ser::Error::custom)?,
            );
        }
        if self.kind == CredentialKind::OAuth {
            object.insert("refresh".to_owned(), Value::String(self.refresh.clone()));
            object.insert("access".to_owned(), Value::String(self.access.clone()));
            object.insert(
                "expires".to_owned(),
                Value::Number(self.expires_at_ms.into()),
            );
        }
        Value::Object(object).serialize(serializer)
    }
}

/// Non-secret credential metadata suitable for provider/status lists.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialInfo {
    pub provider_id: String,
    pub kind: CredentialKind,
}

enum CredentialBacking {
    Memory,
    File(PathBuf),
}

/// Identity of an auth.json snapshot: a re-read is skipped while the file's
/// metadata still matches. Atomic replacement gives every write a new inode on
/// Unix, so even a same-length rewrite inside one timestamp tick is noticed.
#[derive(Clone, Copy, Eq, PartialEq)]
struct AuthFileStamp {
    modified: Option<SystemTime>,
    len: u64,
    #[cfg(unix)]
    inode: u64,
}

struct CachedAuthFile {
    stamp: Option<AuthFileStamp>,
    credentials: BTreeMap<String, Credential>,
}

/// In-memory or auth.json-backed credential storage.
///
/// Reads never wait on writers, so provider enumeration keeps working while
/// another process holds the file. Writers are serialized in-process by
/// `writer` and across processes by an OS lock on the sibling
/// `auth.json.lock` file, both with one bounded wait. File writes use
/// a same-directory private temporary file, `fsync`, and atomic rename; the
/// final auth.json mode is forced to `0600` on Unix.
pub struct CredentialStore {
    backing: CredentialBacking,
    memory: Mutex<BTreeMap<String, Credential>>,
    writer: Mutex<()>,
    cache: Mutex<Option<CachedAuthFile>>,
    environment: EnvironmentLookup,
    lock_wait: Duration,
}

impl CredentialStore {
    fn with_backing(backing: CredentialBacking) -> Self {
        Self {
            backing,
            memory: Mutex::new(BTreeMap::new()),
            writer: Mutex::new(()),
            cache: Mutex::new(None),
            environment: process_environment(),
            lock_wait: AUTH_LOCK_WAIT,
        }
    }

    pub fn in_memory() -> Self {
        Self::with_backing(CredentialBacking::Memory)
    }

    pub fn file(path: impl Into<PathBuf>) -> Self {
        Self::with_backing(CredentialBacking::File(path.into()))
    }

    /// Uses the durable auth.json location defined by `src/config.rs`.
    pub fn default_file() -> Self {
        Self::file(config::auth_path())
    }

    /// Replaces the lookup used by [`Self::read`]. This is chiefly useful for
    /// embedding and tests; catalogs pass their own lookup to
    /// [`Self::read_with_environment`].
    pub fn with_environment(mut self, environment: EnvironmentLookup) -> Self {
        self.environment = environment;
        self
    }

    /// Bounds how long a write waits for another writer. Tests shrink it; the
    /// default suits production because a live holder finishes quickly.
    pub fn with_lock_wait(mut self, wait: Duration) -> Self {
        self.lock_wait = wait;
        self
    }

    pub fn path(&self) -> Option<&Path> {
        match &self.backing {
            CredentialBacking::Memory => None,
            CredentialBacking::File(path) => Some(path),
        }
    }

    /// Returns the current credentials; file stores serve them from the
    /// metadata-validated cache.
    fn load(&self) -> Result<BTreeMap<String, Credential>, CatalogError> {
        match &self.backing {
            CredentialBacking::Memory => Ok(lock_unpoisoned(&self.memory).clone()),
            CredentialBacking::File(path) => self.load_cached_file(path),
        }
    }

    /// Returns the current credentials straight from the backing store.
    /// Writers use this under their locks: the cache is only as fresh as the
    /// stat that validated it.
    fn load_for_update(&self) -> Result<BTreeMap<String, Credential>, CatalogError> {
        match &self.backing {
            CredentialBacking::Memory => Ok(lock_unpoisoned(&self.memory).clone()),
            CredentialBacking::File(path) => read_auth_file(path),
        }
    }

    fn load_cached_file(&self, path: &Path) -> Result<BTreeMap<String, Credential>, CatalogError> {
        let stamp = auth_file_stamp(path)?;
        // Without a modification time two different contents can share a
        // stamp, so such a file is simply never cached.
        let cacheable = stamp.is_none_or(|stamp| stamp.modified.is_some());
        if cacheable
            && let Some(cached) = lock_unpoisoned(&self.cache).as_ref()
            && cached.stamp == stamp
        {
            return Ok(cached.credentials.clone());
        }
        let credentials = read_auth_file(path)?;
        if cacheable {
            // The stamp predates the read, so a write landing between the two
            // invalidates this entry on the next stat instead of hiding.
            *lock_unpoisoned(&self.cache) = Some(CachedAuthFile {
                stamp,
                credentials: credentials.clone(),
            });
        }
        Ok(credentials)
    }

    fn store(&self, credentials: BTreeMap<String, Credential>) -> Result<(), CatalogError> {
        match &self.backing {
            CredentialBacking::Memory => *lock_unpoisoned(&self.memory) = credentials,
            CredentialBacking::File(path) => {
                write_auth_file(path, &credentials)?;
                *lock_unpoisoned(&self.cache) = None;
            }
        }
        Ok(())
    }

    /// Reads the persisted credential without resolving `$ENV` or `!command`
    /// API-key values.
    pub fn read_raw(&self, provider_id: &str) -> Result<Option<Credential>, CatalogError> {
        Ok(self.load()?.get(provider_id).cloned())
    }

    /// Reads a credential and resolves its API key with the store's configured
    /// environment lookup.
    pub fn read(&self, provider_id: &str) -> Result<Option<Credential>, CatalogError> {
        self.read_with_environment(provider_id, &self.environment)
    }

    /// Reads a credential and resolves an API-key config value with `lookup`.
    /// The persisted source remains unchanged.
    pub fn read_with_environment(
        &self,
        provider_id: &str,
        lookup: &EnvironmentLookup,
    ) -> Result<Option<Credential>, CatalogError> {
        let Some(mut credential) = self.read_raw(provider_id)? else {
            return Ok(None);
        };
        if credential.kind == CredentialKind::ApiKey && !credential.key.is_empty() {
            credential.key = resolve_config_value(&credential.key, &credential.environment, lookup)
                .unwrap_or_default();
        }
        Ok(Some(credential))
    }

    /// Lists persisted credentials in provider-ID order without reading any
    /// secret field.
    pub fn list(&self) -> Result<Vec<CredentialInfo>, CatalogError> {
        Ok(self
            .load()?
            .into_iter()
            .map(|(provider_id, credential)| CredentialInfo {
                provider_id,
                kind: credential.kind,
            })
            .collect())
    }

    /// Atomically replaces one credential. `None` from `update` preserves the
    /// current entry, matching the prior storage API; use [`Self::delete`] to
    /// remove it deliberately.
    ///
    /// `update` runs with both writer locks held, so two writers never both
    /// act on the entry as it was.
    pub fn modify<F>(
        &self,
        provider_id: &str,
        update: F,
    ) -> Result<Option<Credential>, CatalogError>
    where
        F: FnOnce(Option<Credential>) -> Result<Option<Credential>, CatalogError>,
    {
        let _writers = self.lock_writers()?;
        let credentials = self.load_for_update()?;
        let current = credentials.get(provider_id).cloned();
        let Some(next) = update(current.clone())? else {
            return Ok(current);
        };

        // `update` may have taken a while. Serialize from a fresh read so a
        // write that reached the file meanwhile (a foreign writer does not
        // share this lock) is not rolled back for other providers.
        let mut credentials = self.load_for_update()?;
        credentials.insert(provider_id.to_owned(), next.clone());
        self.store(credentials)?;
        Ok(Some(next))
    }

    /// Replaces one credential.
    pub fn put(
        &self,
        provider_id: &str,
        credential: Credential,
    ) -> Result<Credential, CatalogError> {
        let stored = credential.clone();
        self.modify(provider_id, move |_| Ok(Some(stored)))?;
        Ok(credential)
    }

    /// Removes one credential and returns whether an entry was present.
    pub fn delete(&self, provider_id: &str) -> Result<bool, CatalogError> {
        let _writers = self.lock_writers()?;
        let mut credentials = self.load_for_update()?;
        let removed = credentials.remove(provider_id).is_some();
        self.store(credentials)?;
        Ok(removed)
    }

    /// Takes the in-process writer lock and then the cross-process file lock
    /// under one deadline, so a wedged holder fails this call instead of
    /// blocking it forever. Readers take neither.
    fn lock_writers(&self) -> Result<WriterGuard<'_>, CatalogError> {
        let deadline = Instant::now() + self.lock_wait;
        let writer = loop {
            match self.writer.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    if Instant::now() >= deadline {
                        return Err(CatalogError::CredentialLockTimeout {
                            wait: self.lock_wait,
                        });
                    }
                    thread::sleep(AUTH_LOCK_RETRY);
                }
            }
        };
        let file = match &self.backing {
            CredentialBacking::Memory => None,
            CredentialBacking::File(path) => {
                Some(acquire_auth_file_lock(path, deadline, self.lock_wait)?)
            }
        };
        Ok(WriterGuard {
            _file: file,
            _writer: writer,
        })
    }
}

/// Both writer locks. Fields drop in declaration order, so the file lock is
/// released before the in-process one.
struct WriterGuard<'a> {
    _file: Option<AuthFileLock>,
    _writer: MutexGuard<'a, ()>,
}

impl Default for CredentialStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

fn auth_file_stamp(path: &Path) -> Result<Option<AuthFileStamp>, CatalogError> {
    match fs::metadata(path) {
        Ok(metadata) => Ok(Some(AuthFileStamp {
            modified: metadata.modified().ok(),
            len: metadata.len(),
            #[cfg(unix)]
            inode: metadata.ino(),
        })),
        Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(CatalogError::Io {
            operation: "read auth.json",
            source,
        }),
    }
}

fn read_auth_file(path: &Path) -> Result<BTreeMap<String, Credential>, CatalogError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(source) if source.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(source) => {
            return Err(CatalogError::Io {
                operation: "read auth.json",
                source,
            });
        }
    };

    let mut bytes = Vec::new();
    let mut limited = file.take((MAX_AUTH_FILE_BYTES + 1) as u64);
    limited
        .read_to_end(&mut bytes)
        .map_err(|source| CatalogError::Io {
            operation: "read auth.json",
            source,
        })?;
    if bytes.len() > MAX_AUTH_FILE_BYTES {
        return Err(CatalogError::CredentialFileTooLarge);
    }
    // Editors on Windows like to prepend a byte-order mark; pi strips it too.
    let content = bytes.strip_prefix(UTF8_BOM).unwrap_or(&bytes);
    if content.is_empty() {
        return Ok(BTreeMap::new());
    }
    serde_json::from_slice(content).map_err(|_| CatalogError::InvalidCredentialFile)
}

fn auth_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn ensure_auth_parent(path: &Path) -> Result<&Path, CatalogError> {
    let parent = auth_parent(path);
    let needs_creation = !parent.exists();
    fs::create_dir_all(parent).map_err(|source| CatalogError::Io {
        operation: "create the auth.json directory",
        source,
    })?;
    #[cfg(unix)]
    if needs_creation {
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).map_err(|source| {
            CatalogError::Io {
                operation: "secure the auth.json directory",
                source,
            }
        })?;
    }
    Ok(parent)
}

fn write_auth_file(
    path: &Path,
    credentials: &BTreeMap<String, Credential>,
) -> Result<(), CatalogError> {
    let mut bytes = serde_json::to_vec_pretty(credentials)
        .map_err(|_| CatalogError::CredentialSerialization)?;
    bytes.push(b'\n');
    atomic_private_write(path, &bytes)
}

fn atomic_private_write(path: &Path, bytes: &[u8]) -> Result<(), CatalogError> {
    let parent = ensure_auth_parent(path)?;
    let file_name = path.file_name().ok_or_else(|| {
        CatalogError::EmbeddedCatalog("auth.json path has no file name".to_owned())
    })?;

    let mut temporary = None;
    let mut file = None;
    for _ in 0..32 {
        let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(
            ".{}.{}.{}.tmp",
            file_name.to_string_lossy(),
            process::id(),
            sequence
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        match options.open(&candidate) {
            Ok(opened) => {
                temporary = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(source) => {
                return Err(CatalogError::Io {
                    operation: "create a private auth.json temporary file",
                    source,
                });
            }
        }
    }

    let temporary = temporary.ok_or_else(|| CatalogError::Io {
        operation: "create a unique auth.json temporary file",
        source: io::Error::new(
            io::ErrorKind::AlreadyExists,
            "temporary file name collision",
        ),
    })?;
    let mut file = file.ok_or_else(|| CatalogError::Io {
        operation: "create an auth.json temporary file",
        source: io::Error::other("temporary file was not retained"),
    })?;
    let write_result = (|| {
        file.write_all(bytes).map_err(|source| CatalogError::Io {
            operation: "write auth.json",
            source,
        })?;
        file.sync_all().map_err(|source| CatalogError::Io {
            operation: "sync auth.json",
            source,
        })?;
        drop(file);
        fs::rename(&temporary, path).map_err(|source| CatalogError::Io {
            operation: "atomically replace auth.json",
            source,
        })?;
        #[cfg(unix)]
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|source| {
            CatalogError::Io {
                operation: "secure auth.json",
                source,
            }
        })?;
        // Directory fsync makes the rename durable where the filesystem
        // supports it. The data file was already synced; unsupported directory
        // syncing is not a reason to reject an otherwise successful write.
        #[cfg(unix)]
        {
            let _ = File::open(parent).and_then(|directory| directory.sync_all());
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

/// The two cross-process locks a writer holds on auth.json.
///
/// `file` is GoshCoder's own exclusive OS lock on `auth.json.goshcoder-lock`,
/// released by the kernel if the process dies. The lock file is never
/// removed: unlinking a locked file lets a waiter that opened the old inode
/// and a newcomer that creates a fresh one both believe they hold the lock.
///
/// `pi` is pi's lock, taken the way its proper-lockfile dependency takes it,
/// so the two tools can share one agent directory: a `auth.json.lock`
/// *directory* created with `mkdir`, whose modification time is refreshed
/// while it is held and which counts as abandoned once that time is more than
/// 30 seconds old (pi's `stale`). Earlier GoshCoder releases used a regular
/// file of that name, which made every pi write fail; one found there is
/// removed.
struct AuthFileLock {
    /// Held for its `Drop`, which releases pi's lock first.
    _pi: PiDirectoryLock,
    file: File,
}

impl Drop for AuthFileLock {
    fn drop(&mut self) {
        // Closing also releases the lock, but unlock explicitly so a held file
        // descriptor never keeps a lock after this guard's logical lifetime.
        // The pi lock goes first (field order), then this one.
        let _ = self.file.unlock();
    }
}

/// pi's `stale` for auth.json, and how often a holder refreshes the lock's
/// modification time (proper-lockfile's default `update` is `stale / 2`).
const PI_LOCK_STALE: Duration = Duration::from_secs(30);
const PI_LOCK_HEARTBEAT: Duration = Duration::from_secs(10);

struct PiDirectoryLock {
    path: PathBuf,
    stop: Option<mpsc::Sender<()>>,
    heartbeat: Option<thread::JoinHandle<()>>,
}

impl Drop for PiDirectoryLock {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(heartbeat) = self.heartbeat.take() {
            let _ = heartbeat.join();
        }
        let _ = fs::remove_dir(&self.path);
    }
}

fn acquire_auth_file_lock(
    path: &Path,
    deadline: Instant,
    wait: Duration,
) -> Result<AuthFileLock, CatalogError> {
    let parent = ensure_auth_parent(path)?;
    let file_name = path.file_name().ok_or_else(|| {
        CatalogError::EmbeddedCatalog("auth.json path has no file name".to_owned())
    })?;
    let lock_path = parent.join(format!("{}.goshcoder-lock", file_name.to_string_lossy()));
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options
        .open(&lock_path)
        .map_err(|source| CatalogError::Io {
            operation: "open the auth.json lock",
            source,
        })?;
    #[cfg(unix)]
    fs::set_permissions(&lock_path, fs::Permissions::from_mode(0o600)).map_err(|source| {
        CatalogError::Io {
            operation: "secure the auth.json lock",
            source,
        }
    })?;

    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(CatalogError::CredentialLockTimeout { wait });
                }
                thread::sleep(AUTH_LOCK_RETRY);
            }
            Err(TryLockError::Error(source)) => {
                return Err(CatalogError::Io {
                    operation: "lock auth.json",
                    source,
                });
            }
        }
    }
    let pi = acquire_pi_directory_lock(path, deadline, wait)?;
    Ok(AuthFileLock { _pi: pi, file })
}

fn acquire_pi_directory_lock(
    path: &Path,
    deadline: Instant,
    wait: Duration,
) -> Result<PiDirectoryLock, CatalogError> {
    // proper-lockfile locks the resolved file, so a symlinked auth.json and
    // its target share one lock.
    let resolved = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut lock_path = resolved.into_os_string();
    lock_path.push(".lock");
    let lock_path = PathBuf::from(lock_path);
    loop {
        match fs::create_dir(&lock_path) {
            Ok(()) => break,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let metadata = fs::symlink_metadata(&lock_path).ok();
                if metadata.as_ref().is_some_and(fs::Metadata::is_file) {
                    // An earlier GoshCoder's lock file: never pi's, never
                    // held by this release.
                    let _ = fs::remove_file(&lock_path);
                    continue;
                }
                let stale = metadata
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                    .is_some_and(|age| age > PI_LOCK_STALE);
                if stale {
                    let _ = fs::remove_dir(&lock_path);
                    continue;
                }
                if Instant::now() >= deadline {
                    return Err(CatalogError::CredentialLockTimeout { wait });
                }
                thread::sleep(AUTH_LOCK_RETRY.max(Duration::from_millis(50)));
            }
            Err(source) => {
                return Err(CatalogError::Io {
                    operation: "lock auth.json for pi",
                    source,
                });
            }
        }
    }
    let (stop, stopped) = mpsc::channel::<()>();
    let heartbeat_path = lock_path.clone();
    let heartbeat = thread::Builder::new()
        .name("auth-lock-heartbeat".to_owned())
        .spawn(move || {
            while let Err(mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(PI_LOCK_HEARTBEAT)
            {
                touch_directory(&heartbeat_path);
            }
        })
        .ok();
    Ok(PiDirectoryLock {
        path: lock_path,
        stop: Some(stop),
        heartbeat,
    })
}

/// Marks a held pi lock as alive by moving its modification time to now.
fn touch_directory(path: &Path) {
    #[cfg(unix)]
    let directory = File::open(path);
    #[cfg(windows)]
    let directory = {
        use std::os::windows::fs::OpenOptionsExt as _;
        // FILE_FLAG_BACKUP_SEMANTICS: required to open a directory handle.
        OpenOptions::new()
            .write(true)
            .custom_flags(0x0200_0000)
            .open(path)
    };
    #[cfg(not(any(unix, windows)))]
    let directory: io::Result<File> = Err(io::ErrorKind::Unsupported.into());
    if let Ok(directory) = directory {
        let _ = directory.set_modified(SystemTime::now());
    }
}

enum TemplatePart {
    Literal(String),
    Environment(String),
}

enum ConfigValueReference {
    Command(String),
    Template(Vec<TemplatePart>),
}

fn append_literal(parts: &mut Vec<TemplatePart>, value: &str) {
    if value.is_empty() {
        return;
    }
    match parts.last_mut() {
        Some(TemplatePart::Literal(previous)) => previous.push_str(value),
        _ => parts.push(TemplatePart::Literal(value.to_owned())),
    }
}

fn is_environment_name(name: &str) -> bool {
    let mut characters = name.bytes();
    let Some(first) = characters.next() else {
        return false;
    };
    if !(first == b'_' || first.is_ascii_alphabetic()) {
        return false;
    }
    characters.all(|character| character == b'_' || character.is_ascii_alphanumeric())
}

fn parse_config_value(config: &str) -> ConfigValueReference {
    if config.starts_with('!') {
        return ConfigValueReference::Command(config.to_owned());
    }

    let mut parts = Vec::new();
    let bytes = config.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let Some(relative_dollar) = config[index..].find('$') else {
            append_literal(&mut parts, &config[index..]);
            break;
        };
        let dollar = index + relative_dollar;
        append_literal(&mut parts, &config[index..dollar]);
        let next = bytes.get(dollar + 1).copied();

        if matches!(next, Some(b'$' | b'!')) {
            append_literal(&mut parts, if next == Some(b'$') { "$" } else { "!" });
            index = dollar + 2;
            continue;
        }

        if next == Some(b'{') {
            let content_start = dollar + 2;
            if let Some(relative_end) = config[content_start..].find('}') {
                let end = content_start + relative_end;
                let name = &config[content_start..end];
                if is_environment_name(name) {
                    parts.push(TemplatePart::Environment(name.to_owned()));
                } else {
                    append_literal(&mut parts, &config[dollar..=end]);
                }
                index = end + 1;
                continue;
            }
            append_literal(&mut parts, "$");
            index = dollar + 1;
            continue;
        }

        let name_start = dollar + 1;
        let mut name_end = name_start;
        while name_end < bytes.len()
            && (bytes[name_end] == b'_' || bytes[name_end].is_ascii_alphanumeric())
        {
            name_end += 1;
        }
        if name_end > name_start && is_environment_name(&config[name_start..name_end]) {
            parts.push(TemplatePart::Environment(
                config[name_start..name_end].to_owned(),
            ));
            index = name_end;
        } else {
            append_literal(&mut parts, "$");
            index = dollar + 1;
        }
    }
    ConfigValueReference::Template(parts)
}

fn resolve_environment_config_value(
    name: &str,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Option<String> {
    scoped_environment
        .get(name)
        .filter(|value| !value.is_empty())
        .cloned()
        .or_else(|| environment_value(lookup, name))
}

fn resolve_template(
    parts: &[TemplatePart],
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Option<String> {
    let mut resolved = String::new();
    for part in parts {
        match part {
            TemplatePart::Literal(value) => resolved.push_str(value),
            TemplatePart::Environment(name) => {
                resolved.push_str(&resolve_environment_config_value(
                    name,
                    scoped_environment,
                    lookup,
                )?);
            }
        }
    }
    Some(resolved)
}

/// Returns the environment name when `config` is exactly one environment
/// reference, such as `$TOKEN` or `${TOKEN}`.
pub fn config_value_environment_name(config: &str) -> Option<String> {
    match parse_config_value(config) {
        ConfigValueReference::Template(parts) if parts.len() == 1 => match &parts[0] {
            TemplatePart::Environment(name) => Some(name.clone()),
            TemplatePart::Literal(_) => None,
        },
        ConfigValueReference::Template(_) | ConfigValueReference::Command(_) => None,
    }
}

/// Returns each referenced environment name once, in first-use order.
pub fn config_value_environment_names(config: &str) -> Vec<String> {
    let ConfigValueReference::Template(parts) = parse_config_value(config) else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for part in parts {
        let TemplatePart::Environment(name) = part else {
            continue;
        };
        if !names.iter().any(|existing| existing == &name) {
            names.push(name);
        }
    }
    names
}

/// Returns referenced variables unavailable in either scoped or process env.
pub fn missing_config_value_environment_names(
    config: &str,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Vec<String> {
    config_value_environment_names(config)
        .into_iter()
        .filter(|name| resolve_environment_config_value(name, scoped_environment, lookup).is_none())
        .collect()
}

/// Reports whether `config` starts with an executable `!command`.
pub fn is_command_config_value(config: &str) -> bool {
    matches!(parse_config_value(config), ConfigValueReference::Command(_))
}

/// Reports whether all template variables resolve. Commands are considered
/// configured without executing them, matching the prior behavior.
pub fn is_config_value_configured(
    config: &str,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> bool {
    missing_config_value_environment_names(config, scoped_environment, lookup).is_empty()
}

/// Resolves a literal, environment template, or cached `!command`.
///
/// `None` indicates a missing template variable, empty command output,
/// non-zero command exit, non-UTF-8 command output, timeout, or output over
/// 1 MiB. Command failures deliberately do not include command text in errors.
/// What a stored API key will be read as, when that is not simply itself.
///
/// pi's `auth.json` treats a value starting with `!` as a command whose
/// output is the key, and `$NAME`/`${NAME}` as environment variables; a key
/// pasted at a prompt is stored verbatim, so a literal `$` or leading `!`
/// would be misread. Both commands say so when that happens.
pub fn interpreted_key_note(key: &str) -> Option<&'static str> {
    if key.starts_with('!') {
        Some(
            "this key starts with `!`, so it is run as a command and its output is used; store `$!` instead of the `!` for a literal one",
        )
    } else if key.contains('$') {
        Some(
            "`$NAME` and `${NAME}` in this key are read from the environment; write `$$` for a literal `$`",
        )
    } else {
        None
    }
}

pub fn resolve_config_value(
    config: &str,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Option<String> {
    match parse_config_value(config) {
        ConfigValueReference::Command(command) => execute_cached_command(&command),
        ConfigValueReference::Template(parts) => {
            resolve_template(&parts, scoped_environment, lookup)
        }
    }
}

/// Resolves a config value without using the process-lifetime command cache.
pub fn resolve_config_value_uncached(
    config: &str,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Option<String> {
    match parse_config_value(config) {
        ConfigValueReference::Command(command) => execute_command(&command),
        ConfigValueReference::Template(parts) => {
            resolve_template(&parts, scoped_environment, lookup)
        }
    }
}

/// Resolves a config value or returns an error that identifies only the
/// requested description and missing variable names.
pub fn resolve_config_value_or_error(
    config: &str,
    description: impl Into<String>,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Result<String, CatalogError> {
    let description = description.into();
    if let Some(value) = resolve_config_value_uncached(config, scoped_environment, lookup) {
        return Ok(value);
    }
    if is_command_config_value(config) {
        return Err(CatalogError::CommandConfigValueFailed { description });
    }
    Err(CatalogError::MissingConfigValue {
        description,
        variables: missing_config_value_environment_names(config, scoped_environment, lookup),
    })
}

/// Resolves configured header values, dropping unresolvable or empty entries.
pub fn resolve_headers(
    headers: &BTreeMap<String, String>,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            resolve_config_value(value, scoped_environment, lookup)
                .filter(|value| !value.is_empty())
                .map(|value| (name.clone(), value))
        })
        .collect()
}

/// Resolves configured header values, failing if any one cannot resolve.
pub fn resolve_headers_or_error(
    headers: &BTreeMap<String, String>,
    description: &str,
    scoped_environment: &BTreeMap<String, String>,
    lookup: &EnvironmentLookup,
) -> Result<BTreeMap<String, String>, CatalogError> {
    let mut resolved = BTreeMap::new();
    for (name, value) in headers {
        let value = resolve_config_value_or_error(
            value,
            format!("{description} header {name:?}"),
            scoped_environment,
            lookup,
        )?;
        resolved.insert(name.clone(), value);
    }
    Ok(resolved)
}

static COMMAND_CACHE: OnceLock<Mutex<BTreeMap<String, Option<String>>>> = OnceLock::new();

fn command_cache() -> &'static Mutex<BTreeMap<String, Option<String>>> {
    COMMAND_CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Clears cached command results. Environment templates are never cached.
pub fn clear_config_value_cache() {
    lock_unpoisoned(command_cache()).clear();
}

fn execute_cached_command(command: &str) -> Option<String> {
    if let Some(cached) = lock_unpoisoned(command_cache()).get(command).cloned() {
        return cached;
    }

    let result = execute_command(command);
    lock_unpoisoned(command_cache()).insert(command.to_owned(), result.clone());
    result
}

fn execute_command(command_config: &str) -> Option<String> {
    let command = command_config.strip_prefix('!')?;
    let mut process = if cfg!(windows) {
        let mut process = Command::new("cmd.exe");
        process.args(["/d", "/s", "/c", command]);
        process
    } else {
        let mut process = Command::new("sh");
        process.args(["-c", command]);
        process
    };
    crate::process::detach_console(&mut process)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = process.spawn().ok()?;
    let stdout = child.stdout.take()?;
    let reader = thread::spawn(move || drain_command_output(stdout));
    let deadline = Instant::now() + COMMAND_TIMEOUT;

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };
    let (output, truncated) = reader.join().ok()?.ok()?;
    if !status.success() || truncated {
        return None;
    }
    let output = String::from_utf8(output).ok()?;
    let output = output.trim().to_owned();
    (!output.is_empty()).then_some(output)
}

fn drain_command_output(mut stdout: impl Read) -> io::Result<(Vec<u8>, bool)> {
    let mut output = Vec::new();
    let mut truncated = false;
    let mut buffer = [0_u8; 8192];
    loop {
        let read = stdout.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        let remaining = COMMAND_OUTPUT_LIMIT.saturating_sub(output.len());
        let kept = remaining.min(read);
        output.extend_from_slice(&buffer[..kept]);
        if kept < read {
            truncated = true;
        }
    }
    Ok((output, truncated))
}

/// Header overrides supplied by provider authentication. `None` explicitly
/// suppresses a protocol default header.
pub type AuthHeaders = BTreeMap<String, Option<String>>;

/// Resolved provider authentication.
///
/// This type deliberately does not implement `Debug`, `Display`, or serde
/// traits because it can hold an API key or resolved bearer header.
#[derive(Clone, Eq, PartialEq)]
pub struct Auth {
    api_key: Option<String>,
    environment: BTreeMap<String, String>,
    headers: AuthHeaders,
    source: String,
    /// Set by [`Catalog::resolve_auth`] for the path that produced this.
    mechanism: AuthMechanism,
}

impl Auth {
    fn with_api_key(
        api_key: String,
        environment: BTreeMap<String, String>,
        headers: AuthHeaders,
        source: impl Into<String>,
    ) -> Self {
        Self {
            api_key: Some(api_key),
            environment,
            headers,
            source: source.into(),
            mechanism: AuthMechanism::Environment,
        }
    }

    fn without_api_key(
        environment: BTreeMap<String, String>,
        headers: AuthHeaders,
        source: impl Into<String>,
    ) -> Self {
        Self {
            api_key: None,
            environment,
            headers,
            source: source.into(),
            mechanism: AuthMechanism::Environment,
        }
    }

    fn via(mut self, mechanism: AuthMechanism) -> Self {
        self.mechanism = mechanism;
        self
    }

    /// Where this credential came from. Not a secret.
    pub fn mechanism(&self) -> AuthMechanism {
        self.mechanism
    }

    /// The `-` key a gateway-authenticated request carries: Aperture injects
    /// the real upstream credential server-side and only needs the header to
    /// be present.
    fn placeholder(source: impl Into<String>) -> Self {
        Self::with_api_key(
            APERTURE_PLACEHOLDER_KEY.to_owned(),
            BTreeMap::new(),
            BTreeMap::new(),
            source,
        )
    }

    /// Returns the key for a request builder. Callers must not log it.
    pub fn api_key(&self) -> Option<&str> {
        self.api_key.as_deref()
    }

    pub fn environment(&self) -> &BTreeMap<String, String> {
        &self.environment
    }

    /// Returns auth header overrides. Values are request secrets and must not
    /// be logged.
    pub fn headers(&self) -> &AuthHeaders {
        &self.headers
    }

    pub fn header(&self, name: &str) -> Option<Option<&str>> {
        self.headers.get(name).map(|value| value.as_deref())
    }

    /// Non-secret explanation of where the credential was discovered.
    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn is_ambient(&self) -> bool {
        self.api_key.as_deref() == Some(AUTHENTICATED_SENTINEL)
    }
}

/// The result of model resolution, carrying a model copy and secret-bearing
/// request auth separately.
///
/// It intentionally does not implement `Debug`, because effective headers can
/// contain values resolved from credential-scoped templates.
pub struct ResolvedModel {
    pub model: llm::Model,
    auth: Auth,
    effective_headers: AuthHeaders,
}

impl ResolvedModel {
    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// Returns static model headers after config-value expansion, combined
    /// with auth headers. `None` suppresses a default protocol header.
    pub fn effective_headers(&self) -> &AuthHeaders {
        &self.effective_headers
    }

    pub fn into_parts(self) -> (llm::Model, Auth) {
        (self.model, self.auth)
    }
}

/// Provider collection backed by the embedded catalog and optional auth store.
///
/// Clones share the credential store and read-only catalog data. This allows
/// request-scoped tools to resolve current credentials without retaining a
/// borrow of a session constructor.
#[derive(Clone)]
pub struct Catalog {
    data: &'static BuiltinData,
    credentials: Option<Arc<CredentialStore>>,
    environment: EnvironmentLookup,
    file_exists: FileExists,
    credential_warning: Arc<Mutex<Option<String>>>,
    dynamic_paths: DynamicPaths,
    /// The gateway-integration state layered over the embedded snapshot.
    /// Clones share it, so a sync performed through one handle is visible to
    /// every other handle on the next read.
    dynamic: Arc<Mutex<Option<Arc<DynamicLayer>>>>,
}

impl Catalog {
    /// Creates a catalog using the current process environment.
    pub fn new(credentials: Option<Arc<CredentialStore>>) -> Result<Self, CatalogError> {
        Self::with_environment_and_file_exists(
            credentials,
            process_environment(),
            Arc::new(default_file_exists),
        )
    }

    /// Creates a catalog that persists credentials at `config::auth_path()`.
    pub fn with_default_credentials() -> Result<Self, CatalogError> {
        Self::new(Some(Arc::new(CredentialStore::default_file())))
    }

    pub fn with_environment(
        credentials: Option<Arc<CredentialStore>>,
        environment: EnvironmentLookup,
    ) -> Result<Self, CatalogError> {
        Self::with_environment_and_file_exists(
            credentials,
            environment,
            Arc::new(default_file_exists),
        )
    }

    /// Creates a catalog with injectable environment and ADC file checks.
    pub fn with_environment_and_file_exists(
        credentials: Option<Arc<CredentialStore>>,
        environment: EnvironmentLookup,
        file_exists: FileExists,
    ) -> Result<Self, CatalogError> {
        let dynamic_paths = DynamicPaths::from_environment(&environment);
        Ok(Self {
            data: builtin_data()?,
            credentials,
            environment,
            file_exists,
            credential_warning: Arc::new(Mutex::new(None)),
            dynamic_paths,
            dynamic: Arc::new(Mutex::new(None)),
        })
    }

    /// Replaces where the gateway integrations' state is read from. Tests
    /// point this at a temporary agent directory; [`DynamicPaths::disabled`]
    /// turns the layer off entirely.
    #[must_use]
    pub fn with_dynamic_paths(mut self, paths: DynamicPaths) -> Self {
        self.dynamic_paths = paths;
        self.dynamic = Arc::new(Mutex::new(None));
        self
    }

    /// Where this catalog reads the gateway integrations' state from.
    pub fn dynamic_paths(&self) -> &DynamicPaths {
        &self.dynamic_paths
    }

    /// Forces the next read to reload OmniRoute and Aperture state. A sync
    /// performed inside the running process calls this so it never depends
    /// on file-timestamp granularity to notice its own write.
    pub fn refresh_dynamic(&self) {
        *lock_unpoisoned(&self.dynamic) = None;
    }

    /// Returns the resolved Aperture routing state, or `None` when no gateway
    /// is configured. It powers diagnostics and the per-request rewrite.
    pub fn aperture_state(&self) -> Option<aperture::ApertureState> {
        let layer = self.dynamic();
        layer.aperture.configured.then(|| layer.aperture.clone())
    }

    /// Applies the per-request rewrites pi's Aperture extension installs in
    /// its stream wrappers: model-id qualification for gateway-routed models
    /// plus the `Referer` and live `x-session-id` provenance headers. A model
    /// that is not gateway-routed is borrowed unchanged.
    pub fn aperture_request_model<'a>(
        &self,
        model: &'a llm::Model,
        session_id: &str,
    ) -> Cow<'a, llm::Model> {
        let layer = self.dynamic();
        aperture::rewrite_request_model(Some(&layer.aperture), model, session_id)
    }

    fn dynamic(&self) -> Arc<DynamicLayer> {
        let fingerprint = self.dynamic_paths.fingerprint();
        let mut cached = lock_unpoisoned(&self.dynamic);
        if let Some(layer) = cached.as_ref()
            && layer.fingerprint == fingerprint
        {
            return Arc::clone(layer);
        }
        let layer = Arc::new(build_dynamic_layer(
            self.data,
            &self.dynamic_paths,
            fingerprint,
            environment_value(&self.environment, aperture::BASE_URL_ENV),
        ));
        *cached = Some(Arc::clone(&layer));
        layer
    }

    pub fn credentials(&self) -> Option<&CredentialStore> {
        self.credentials.as_deref()
    }

    /// Explains a credential-file read that resolution had to skip. Resolution
    /// degrades to ambient environment credentials in that case; a CLI can show
    /// this so the user learns their auth.json was ignored rather than empty.
    pub fn credential_store_warning(&self) -> Option<String> {
        lock_unpoisoned(&self.credential_warning).clone()
    }

    /// Returns every statically known provider ID in lexical order.
    pub fn provider_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = PROVIDER_DEFINITIONS
            .iter()
            .map(|definition| definition.id.to_owned())
            .collect();
        ids.sort_unstable();
        ids
    }

    /// Returns provider IDs present in embedded model data, in lexical order.
    pub fn builtin_provider_ids(&self) -> Vec<String> {
        self.data.models.keys().cloned().collect()
    }

    /// Returns an independent provider/model view.
    ///
    /// The embedded snapshot is layered with the gateway integrations: `omni`
    /// reads its base URL and models from `omniroute.json`, the dedicated
    /// `aperture` provider serves the synchronized gateway cache (so models
    /// load instantly, even offline), and a provider routed through an
    /// Aperture proxy carries the gateway URL, API override, and gateway model
    /// filter on every model while keeping bare model ids for the picker.
    pub fn provider(&self, id: &str) -> Option<Provider> {
        self.provider_with_layer(&self.dynamic(), id)
    }

    fn provider_with_layer(&self, layer: &DynamicLayer, id: &str) -> Option<Provider> {
        let definition = provider_definition(id)?;
        let mut base_url = definition.base_url.to_owned();
        let mut models: Vec<llm::Model> = match layer.live_models(id) {
            Some(models) => models.clone(),
            None => self
                .data
                .models
                .get(id)
                .map(|models| models.values().cloned().collect())
                .unwrap_or_default(),
        };
        if id == omniroute::OMNI_PROVIDER_ID {
            if let Some(omni) = &layer.omni {
                base_url = omni.base_url.clone();
                models = omni.models.clone();
            }
        } else if id == aperture::DEDICATED_PROVIDER_ID {
            if let Some(dedicated) = &layer.dedicated {
                base_url = dedicated.base_url.clone();
                models = dedicated.models.clone();
            }
        } else if let Some(route) = layer.aperture.routes.get(id) {
            base_url = route.base_url.clone();
            models = models
                .iter()
                .filter_map(|model| aperture::apply_proxy_route(model, route))
                .collect();
        }
        let raw_compat = self.data.raw_compat.get(id).cloned().unwrap_or_default();
        Some(Provider {
            id: definition.id.to_owned(),
            name: definition.name.to_owned(),
            base_url,
            key_name: definition.key_name.to_owned(),
            env_keys: definition
                .env_keys
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
            auth_kind: definition.auth_kind,
            supports_oauth: definition.supports_oauth,
            models,
            raw_compat,
        })
    }

    /// Returns every statically known provider in lexical ID order.
    pub fn providers(&self) -> Vec<Provider> {
        let layer = self.dynamic();
        self.provider_ids()
            .into_iter()
            .filter_map(|id| self.provider_with_layer(&layer, &id))
            .collect()
    }

    /// Returns an independent model copy, seen through the same gateway layer
    /// as [`Catalog::provider`].
    pub fn model(&self, provider_id: &str, model_id: &str) -> Option<llm::Model> {
        let layer = self.dynamic();
        self.model_with_layer(&layer, provider_id, model_id)
            .or_else(|| self.agent_model_named(&layer, provider_id, model_id))
    }

    /// [`Self::model`] for models the catalog lists, and no others.
    fn listed_model(&self, provider_id: &str, model_id: &str) -> Option<llm::Model> {
        self.model_with_layer(&self.dynamic(), provider_id, model_id)
    }

    /// A model named for a coding agent GoshCoder runs that the catalog has
    /// no entry for. The agent knows its own models, and not every agent
    /// lists them, so the name is passed on as given: the agent's `default`
    /// entry under that name. A name the agent does not know is the
    /// agent's to refuse.
    fn agent_model_named(
        &self,
        layer: &DynamicLayer,
        provider_id: &str,
        model_id: &str,
    ) -> Option<llm::Model> {
        let definition = provider_definition(provider_id)?;
        if definition.auth_kind != AuthKind::Agent || !passable_model_name(model_id) {
            return None;
        }
        let default = self.model_with_layer(layer, provider_id, crate::agents::DEFAULT_MODEL)?;
        // The same model reached over the vendor's API, where it is known.
        let sized = agent_api_provider(provider_id)
            .and_then(|api_provider| self.data.models.get(api_provider))
            .and_then(|models| models.get(model_id));
        Some(llm::Model {
            id: model_id.to_owned(),
            name: model_id.to_owned(),
            context_window: sized.map_or(default.context_window, |sized| sized.context_window),
            max_tokens: sized.map_or(default.max_tokens, |sized| sized.max_tokens),
            ..default
        })
    }

    fn model_with_layer(
        &self,
        layer: &DynamicLayer,
        provider_id: &str,
        model_id: &str,
    ) -> Option<llm::Model> {
        if provider_id == omniroute::OMNI_PROVIDER_ID
            && let Some(omni) = &layer.omni
        {
            return omni
                .models
                .iter()
                .find(|model| model.id == model_id)
                .cloned();
        }
        if provider_id == aperture::DEDICATED_PROVIDER_ID
            && let Some(dedicated) = &layer.dedicated
        {
            // Before catalog ids were always provider-qualified, a model on a
            // path-embedding API (Gemini, Vertex, Bedrock) was stored under
            // its bare id; a session or default saved then still resolves.
            return dedicated
                .models
                .iter()
                .find(|model| model.id == model_id)
                .or_else(|| {
                    dedicated.models.iter().find(|model| {
                        aperture::embeds_model_id_in_path(&model.api)
                            && aperture::strip_catalog_prefix(&model.api, &model.id) == model_id
                    })
                })
                .cloned();
        }
        let model = match layer.live_models(provider_id) {
            Some(models) => models.iter().find(|model| model.id == model_id)?,
            None => self.data.models.get(provider_id)?.get(model_id)?,
        };
        match layer.aperture.routes.get(provider_id) {
            Some(route) => aperture::apply_proxy_route(model, route),
            None => Some(model.clone()),
        }
    }

    /// Reads the catalog's injected environment, so request-path settings
    /// follow the same lookup tests substitute.
    pub fn environment_value(&self, name: &str) -> Option<String> {
        environment_value(&self.environment, name)
    }

    /// R31-P0-02B: Captures an immutable snapshot of ALL provider, auth, agent-discovery, and
    /// Vertex ADC environment/file lookups STRICTLY OUTSIDE internal/ranked locks so subsequent
    /// validation or target resolution under locks NEVER invokes an externally supplied
    /// [`EnvironmentLookup`] or [`FileExists`] callback!
    pub fn snapshot_env_unlocked(&self) -> Self {
        let mut env_names: BTreeSet<&str> = BTreeSet::new();
        for def in PROVIDER_DEFINITIONS {
            for &k in def.env_keys {
                env_names.insert(k);
            }
            let agent_var = crate::agents::override_variable(def.id);
            if !agent_var.is_empty() {
                env_names.insert(agent_var);
            }
        }
        for &k in &ANTHROPIC_ENVIRONMENT {
            env_names.insert(k);
        }
        for &k in &[
            "PATH",
            "PATHEXT",
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "CLOUDFLARE_API_KEY",
            "CLOUDFLARE_ACCOUNT_ID",
            "CLOUDFLARE_GATEWAY_ID",
            "AWS_ACCESS_KEY_ID",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_SESSION_TOKEN",
            "AWS_REGION",
            "AWS_DEFAULT_REGION",
            "AWS_PROFILE",
            "AWS_SHARED_CREDENTIALS_FILE",
            "AWS_CONFIG_FILE",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
            "GOOGLE_CLOUD_API_KEY",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
            "GCLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
            aperture::BASE_URL_ENV,
            omniroute::ENV_SERVER_URL,
            config::ENV_AGENT_DIR,
        ] {
            env_names.insert(k);
        }
        let mut captured_env: BTreeMap<String, String> = BTreeMap::new();
        for name in env_names {
            if let Some(val) = environment_value(&self.environment, name) {
                captured_env.insert(name.to_owned(), val);
            }
        }
        let mut adc_existing: BTreeSet<PathBuf> = BTreeSet::new();
        if let Some(adc_path) = captured_env
            .get("GOOGLE_APPLICATION_CREDENTIALS")
            .filter(|p| !p.is_empty())
        {
            let p = PathBuf::from(adc_path);
            if (self.file_exists)(&p) {
                adc_existing.insert(p);
            }
        }
        if let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) {
            let p = PathBuf::from(home)
                .join(".config")
                .join("gcloud")
                .join("application_default_credentials.json");
            if (self.file_exists)(&p) {
                adc_existing.insert(p);
            }
        }
        let captured_env = Arc::new(captured_env);
        let adc_existing = Arc::new(adc_existing);
        let snap_env: EnvironmentLookup =
            Arc::new(move |name: &str| captured_env.get(name).cloned());
        let snap_exists: FileExists = Arc::new(move |path: &Path| adc_existing.contains(path));
        Self {
            data: self.data,
            credentials: self.credentials.clone(),
            environment: snap_env,
            file_exists: snap_exists,
            credential_warning: Arc::clone(&self.credential_warning),
            dynamic_paths: self.dynamic_paths.clone(),
            dynamic: Arc::clone(&self.dynamic),
        }
    }

    /// Returns raw protocol compatibility metadata for one model.
    pub fn raw_compat(&self, provider_id: &str, model_id: &str) -> Option<Value> {
        self.data
            .raw_compat
            .get(provider_id)
            .and_then(|models| models.get(model_id))
            .cloned()
    }

    /// Resolves stored or ambient authentication for a known provider.
    pub fn resolve_auth(&self, provider_id: &str) -> Result<Option<Auth>, CatalogError> {
        self.resolve_auth_with_optional_key(provider_id, None, false)
    }

    /// Resolves auth, giving a direct API-key override precedence over stored
    /// and ambient API-key credentials.
    pub fn resolve_auth_with_key(
        &self,
        provider_id: &str,
        api_key: &str,
    ) -> Result<Option<Auth>, CatalogError> {
        self.resolve_auth_with_optional_key(
            provider_id,
            (!api_key.is_empty()).then_some(api_key),
            false,
        )
    }

    /// Resolves auth that must come from `required`, or fails without
    /// offering anything else.
    ///
    /// Ordinary resolution takes the first credential in its precedence
    /// order, which is right for the session's own model and wrong for a
    /// caller the user gave a billing choice to: a stored credential that
    /// is removed would otherwise hand the request to an API key that
    /// happens to be in the environment. The one mechanism that can be asked
    /// for from behind another is the environment key, which a stored
    /// credential shadows.
    pub fn resolve_auth_requiring(
        &self,
        provider_id: &str,
        required: AuthMechanism,
    ) -> Result<Auth, CatalogError> {
        if required == AuthMechanism::Environment {
            // Looked up first and past the stored credential, so an expired
            // stored login cannot fail a request that never meant to use it.
            return match self.resolve_auth_with_optional_key(provider_id, None, true)? {
                Some(auth) if auth.mechanism() == required => Ok(auth),
                None if self.retired_holder(provider_id, true).is_some() => {
                    Err(self.not_configured(provider_id, true))
                }
                other => Err(CatalogError::AuthMechanismMismatch {
                    provider_id: provider_id.to_owned(),
                    required,
                    actual: other.map(|auth| auth.mechanism()),
                }),
            };
        }
        match self.resolve_auth(provider_id)? {
            Some(auth) if auth.mechanism() == required => Ok(auth),
            other => Err(CatalogError::AuthMechanismMismatch {
                provider_id: provider_id.to_owned(),
                required,
                actual: other.map(|auth| auth.mechanism()),
            }),
        }
    }

    /// Which mechanism [`Self::resolve_auth`] would use for a provider right
    /// now, decided as [`Self::has_credential`] is: without running a
    /// `!command` key, so a settings screen can ask about every provider.
    pub fn auth_overview(&self, provider_id: &str) -> AuthOverview {
        let Some(definition) = provider_definition(provider_id) else {
            return AuthOverview::default();
        };
        if definition.auth_kind == AuthKind::Agent {
            let environment = self.find_environment_keys(provider_id);
            let installed =
                crate::agents::installed(provider_id, &|name| self.environment_value(name));
            return AuthOverview {
                // The agent prefers a key over its own sign-in.
                active: installed.then_some(if environment.is_empty() {
                    AuthMechanism::AgentLogin
                } else {
                    AuthMechanism::Environment
                }),
                environment,
                environment_shadowed: false,
            };
        }
        let environment = self.find_environment_keys(provider_id);
        let stored = self
            .credentials
            .as_ref()
            .and_then(|store| store.read_raw(provider_id).ok().flatten())
            .map(|credential| credential.kind().clone());
        let stored_mechanism = match stored {
            // A login stored for a provider GoshCoder has no sign-in for is
            // not one it can use.
            Some(CredentialKind::OAuth) if definition.supports_oauth => {
                Some(AuthMechanism::OauthLogin)
            }
            Some(CredentialKind::ApiKey) => Some(AuthMechanism::StoredKey),
            _ => None,
        };

        let layer = self.dynamic();
        let active = if provider_id == aperture::DEDICATED_PROVIDER_ID {
            layer.dedicated.is_some().then_some(AuthMechanism::Gateway)
        } else if layer
            .aperture
            .routes
            .get(provider_id)
            .is_some_and(|route| !route.passthrough)
        {
            // A stored login is sent through the gateway, or, where the
            // provider has no sign-in, stands in the gateway's way.
            if stored == Some(CredentialKind::OAuth) {
                stored_mechanism
            } else {
                Some(AuthMechanism::Gateway)
            }
        } else if stored.is_some() {
            // A stored entry owns the provider even when it is of a kind the
            // provider cannot use, exactly as resolution treats it.
            stored_mechanism
        } else {
            // No stored entry: only the environment and the gateway files
            // are consulted, neither of which blocks.
            self.resolve_auth_with_optional_key(provider_id, None, true)
                .ok()
                .flatten()
                .map(|auth| auth.mechanism())
        };
        // A token of a retired sign-in saved as a key is no credential.
        let active = active.filter(|_| self.retired_holder(provider_id, false).is_none());
        // Nor is one in the variable resolution would read: there is then no
        // environment key to ask for.
        let environment_shadowed = !environment.is_empty()
            && matches!(
                active,
                Some(AuthMechanism::OauthLogin | AuthMechanism::StoredKey)
            )
            && self.retired_holder(provider_id, true).is_none();
        AuthOverview {
            active,
            environment,
            environment_shadowed,
        }
    }

    /// `skip_stored` resolves as though `auth.json` held nothing for the
    /// provider, which is how an environment key is reached from behind a
    /// stored credential.
    fn resolve_auth_with_optional_key(
        &self,
        provider_id: &str,
        override_key: Option<&str>,
        skip_stored: bool,
    ) -> Result<Option<Auth>, CatalogError> {
        let Some(definition) = provider_definition(provider_id) else {
            return Ok(None);
        };
        // A driven agent holds its own credential; all there is to resolve
        // is whether it is installed and which of its ways of paying it
        // would use.
        if definition.auth_kind == AuthKind::Agent {
            return Ok(self
                .auth_overview(provider_id)
                .active
                .filter(|_| override_key.is_none())
                .map(|mechanism| Auth::placeholder(definition.name).via(mechanism)));
        }

        if let Some(override_key) = override_key {
            let override_credential = Credential::api_key(override_key);
            return Ok(self
                .build_api_key_auth(definition, Some(&override_credential), "override")
                .map(|auth| auth.via(AuthMechanism::Override)));
        }

        let layer = self.dynamic();
        // The dedicated aperture provider is gateway-authenticated: Aperture
        // injects the upstream credential server-side, so there is no user
        // key to look for and the provider counts as configured whenever a
        // gateway with the dedicated capability is set up.
        if provider_id == aperture::DEDICATED_PROVIDER_ID {
            return Ok(layer
                .dedicated
                .is_some()
                .then(|| Auth::placeholder("aperture gateway").via(AuthMechanism::Gateway)));
        }
        // A proxied non-passthrough provider replaces its api-key auth with
        // the gateway placeholder so it stays in the model picker without a
        // local key. A stored login is still sent: upstream only replaces
        // the api-key resolver on the wrapped provider
        // (`proxy/runtime.ts`). One that has expired falls back to the
        // placeholder rather than surfacing, because the gateway can still
        // serve the request.
        if let Some(route) = layer.aperture.routes.get(provider_id)
            && !route.passthrough
        {
            if !skip_stored
                && let Some(store) = &self.credentials
                && let Some(stored) = self.read_stored_credential(store, provider_id)
                && matches!(stored.kind(), CredentialKind::OAuth)
            {
                // A login for a provider GoshCoder has no sign-in for (one
                // it signed in to before, or another tool's) owns the
                // provider here as it does without a gateway: it is not
                // sent, and the gateway's account does not take its place.
                if !definition.supports_oauth {
                    return Ok(None);
                }
                if let Ok(Some(auth)) = self.resolve_stored_login(provider_id, &stored) {
                    return Ok(Some(auth.via(AuthMechanism::OauthLogin)));
                }
            }
            return Ok(Some(
                Auth::placeholder("aperture proxy").via(AuthMechanism::Gateway),
            ));
        }

        if !skip_stored
            && let Some(store) = &self.credentials
            && let Some(stored) = self.read_stored_credential(store, provider_id)
        {
            match stored.kind() {
                CredentialKind::ApiKey => {
                    return Ok(self
                        .build_api_key_auth(definition, Some(&stored), "stored credential")
                        .map(|auth| auth.via(AuthMechanism::StoredKey)));
                }
                CredentialKind::OAuth => {
                    // A stored login owns its provider. Do not silently
                    // fall back to an ambient API key if it has expired, or
                    // if the provider has no sign-in (any more) to use the
                    // login with: that resolves to nothing, here.
                    return Ok(self
                        .resolve_stored_login(provider_id, &stored)?
                        .map(|auth| auth.via(AuthMechanism::OauthLogin)));
                }
                CredentialKind::Other(_) => return Ok(None),
            }
        }

        let auth = self.build_api_key_auth(definition, None, "").map(|auth| {
            let mechanism = if auth.is_ambient() {
                AuthMechanism::Ambient
            } else {
                AuthMechanism::Environment
            };
            auth.via(mechanism)
        });
        // A configured OmniRoute gateway needs no key: the upstream extension
        // registers the provider with the public placeholder, so the models
        // stay in the picker and requests carry that bearer value.
        if auth.is_none() && provider_id == omniroute::OMNI_PROVIDER_ID && layer.omni.is_some() {
            return Ok(Some(
                Auth::with_api_key(
                    omniroute::PUBLIC_API_KEY.to_owned(),
                    BTreeMap::new(),
                    BTreeMap::new(),
                    "OmniRoute public gateway",
                )
                .via(AuthMechanism::Gateway),
            ));
        }
        Ok(auth)
    }

    /// Reads a stored credential, degrading to ambient resolution when the
    /// file cannot be read: an unreadable auth.json should cost the user its
    /// stored entries, not every environment-configured provider as well.
    fn read_stored_credential(
        &self,
        store: &CredentialStore,
        provider_id: &str,
    ) -> Option<Credential> {
        match store.read_with_environment(provider_id, &self.environment) {
            Ok(credential) => {
                *lock_unpoisoned(&self.credential_warning) = None;
                credential
            }
            Err(error) => {
                *lock_unpoisoned(&self.credential_warning) = Some(error.to_string());
                None
            }
        }
    }

    /// The auth a login stored for the provider gives a request. `Ok(None)`
    /// is a login for a provider GoshCoder has no use of one for (another
    /// tool's, or a sign-in it no longer performs); an error is one it would
    /// use that has run out. Nothing is renewed and nothing is written:
    /// [`oauth::stored_login_key`] says what each kind of login is worth.
    fn resolve_stored_login(
        &self,
        provider_id: &str,
        stored: &Credential,
    ) -> Result<Option<Auth>, CatalogError> {
        let Some(provider) = oauth::OAuthProviderId::parse(provider_id) else {
            return Ok(None);
        };
        match oauth::stored_login_key(provider, stored, SystemTime::now()) {
            Some(key) => Ok(Some(Auth::with_api_key(
                key.to_owned(),
                BTreeMap::new(),
                BTreeMap::new(),
                "OAuth",
            ))),
            None => Err(CatalogError::StoredLoginExpired {
                provider_id: provider_id.to_owned(),
            }),
        }
    }

    fn build_api_key_auth(
        &self,
        definition: &ProviderDefinition,
        credential: Option<&Credential>,
        source: &str,
    ) -> Option<Auth> {
        match definition.auth_kind {
            AuthKind::EnvKey => self.resolve_environment_key_auth(definition, credential, source),
            AuthKind::Anthropic => self.resolve_anthropic_auth(credential, source),
            AuthKind::CloudflareWorkersAi => {
                self.resolve_cloudflare_auth(credential, source, false)
            }
            AuthKind::CloudflareAiGateway => self.resolve_cloudflare_auth(credential, source, true),
            AuthKind::AmbientBedrock => self.resolve_bedrock_auth(credential, source),
            AuthKind::Vertex => self.resolve_vertex_auth(credential, source),
            AuthKind::MetaBearer => self.resolve_meta_auth(definition, credential, source),
            // A coding agent takes no key of GoshCoder's.
            AuthKind::Agent => None,
        }
    }

    fn resolve_environment_key_auth(
        &self,
        definition: &ProviderDefinition,
        credential: Option<&Credential>,
        source: &str,
    ) -> Option<Auth> {
        if let Some(credential) = credential.filter(|credential| !credential.key().is_empty()) {
            return Some(Auth::with_api_key(
                credential.key().to_owned(),
                credential.environment().clone(),
                BTreeMap::new(),
                source,
            ));
        }
        for environment_name in definition.env_keys {
            if let Some(value) = environment_value(&self.environment, environment_name) {
                return Some(Auth::with_api_key(
                    value,
                    BTreeMap::new(),
                    BTreeMap::new(),
                    *environment_name,
                ));
            }
        }
        None
    }

    /// The first of Anthropic's credential variables that is set: the one a
    /// request reads, whatever the ones after it hold.
    fn anthropic_environment_key(&self) -> Option<(&'static str, String)> {
        ANTHROPIC_ENVIRONMENT
            .into_iter()
            .find_map(|name| environment_value(&self.environment, name).map(|value| (name, value)))
    }

    fn resolve_anthropic_auth(
        &self,
        credential: Option<&Credential>,
        source: &str,
    ) -> Option<Auth> {
        // A Claude subscription token is not an API key, wherever it is
        // held. The credential the order selects is used or, when it is such
        // a token, nothing is: no key further down takes its place.
        let subscription_token = |key: &str| key.contains(CLAUDE_SUBSCRIPTION_TOKEN_MARK);
        if let Some(credential) = credential.filter(|credential| !credential.key().is_empty()) {
            if subscription_token(credential.key()) {
                return None;
            }
            return Some(Auth::with_api_key(
                credential.key().to_owned(),
                credential.environment().clone(),
                BTreeMap::new(),
                source,
            ));
        }
        let (name, value) = self.anthropic_environment_key()?;
        if name == CLAUDE_SUBSCRIPTION_TOKEN_VARIABLE || subscription_token(&value) {
            return None;
        }
        let mut headers = BTreeMap::new();
        if name == "ANTHROPIC_AUTH_TOKEN" {
            headers.insert("Authorization".to_owned(), Some(format!("Bearer {value}")));
            headers.insert("x-api-key".to_owned(), None);
        }
        Some(Auth::with_api_key(value, BTreeMap::new(), headers, name))
    }

    fn resolve_cloudflare_auth(
        &self,
        credential: Option<&Credential>,
        source: &str,
        gateway: bool,
    ) -> Option<Auth> {
        let resolve = |name: &str| {
            credential
                .and_then(|credential| {
                    if name == "CLOUDFLARE_API_KEY" {
                        (!credential.key().is_empty()).then(|| credential.key().to_owned())
                    } else {
                        credential
                            .environment()
                            .get(name)
                            .filter(|value| !value.is_empty())
                            .cloned()
                    }
                })
                .or_else(|| environment_value(&self.environment, name))
        };
        let api_key = resolve("CLOUDFLARE_API_KEY")?;
        let account_id = resolve("CLOUDFLARE_ACCOUNT_ID")?;
        let gateway_id = gateway.then(|| resolve("CLOUDFLARE_GATEWAY_ID")).flatten();
        if gateway && gateway_id.is_none() {
            return None;
        }

        let mut environment = BTreeMap::from([("CLOUDFLARE_ACCOUNT_ID".to_owned(), account_id)]);
        let mut headers = BTreeMap::new();
        if let Some(gateway_id) = gateway_id {
            environment.insert("CLOUDFLARE_GATEWAY_ID".to_owned(), gateway_id);
            headers.insert(
                "cf-aig-authorization".to_owned(),
                Some(format!("Bearer {api_key}")),
            );
            headers.insert("Authorization".to_owned(), None);
            headers.insert("x-api-key".to_owned(), None);
        }
        Some(Auth::with_api_key(
            api_key,
            environment,
            headers,
            if source.is_empty() {
                "CLOUDFLARE_API_KEY"
            } else {
                source
            },
        ))
    }

    fn resolve_bedrock_auth(&self, credential: Option<&Credential>, source: &str) -> Option<Auth> {
        if let Some(credential) = credential.filter(|credential| !credential.key().is_empty()) {
            return Some(Auth::with_api_key(
                credential.key().to_owned(),
                credential.environment().clone(),
                BTreeMap::new(),
                source,
            ));
        }
        // pi's "aws-profile" login stores `{type: api_key, env: {AWS_PROFILE}}`
        // with no key: the credential's env is an AWS source in its own right
        // and travels with the auth so the wire layer sees the same profile.
        let scoped = credential
            .map(|credential| credential.environment().clone())
            .unwrap_or_default();
        let found = |name: &'static str| -> Option<&str> {
            if scoped.get(name).is_some_and(|value| !value.is_empty()) {
                Some(source)
            } else {
                environment_value(&self.environment, name).map(|_| name)
            }
        };
        if let (Some(key_source), Some(_)) =
            (found("AWS_ACCESS_KEY_ID"), found("AWS_SECRET_ACCESS_KEY"))
        {
            return Some(Auth::with_api_key(
                AUTHENTICATED_SENTINEL.to_owned(),
                scoped.clone(),
                BTreeMap::new(),
                key_source,
            ));
        }
        // pi lists AWS_PROFILE, container credentials and
        // AWS_WEB_IDENTITY_TOKEN_FILE too, and reaches them all through the
        // AWS SDK's default chain. GoshCoder signs with static keys (from the
        // environment or a profile), a profile's credential_process, or
        // container credentials, so only those count: an SSO, assume-role or
        // web-identity setup is not reported as configured, because every
        // request would fail with "no AWS credentials found".
        let profile = scoped
            .get("AWS_PROFILE")
            .filter(|value| !value.is_empty())
            .cloned()
            .map(|profile| (profile, source))
            .or_else(|| {
                environment_value(&self.environment, "AWS_PROFILE")
                    .map(|profile| (profile, "AWS_PROFILE"))
            });
        if let Some((profile, profile_source)) = profile {
            let lookup = |name: &str| {
                scoped
                    .get(name)
                    .filter(|value| !value.is_empty())
                    .cloned()
                    .or_else(|| environment_value(&self.environment, name))
            };
            if bedrock::profile_has_supported_credentials(&profile, &lookup) {
                return Some(Auth::with_api_key(
                    AUTHENTICATED_SENTINEL.to_owned(),
                    scoped.clone(),
                    BTreeMap::new(),
                    profile_source,
                ));
            }
        }
        for environment_name in [
            "AWS_BEARER_TOKEN_BEDROCK",
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        ] {
            if let Some(found_source) = found(environment_name) {
                return Some(Auth::with_api_key(
                    AUTHENTICATED_SENTINEL.to_owned(),
                    scoped.clone(),
                    BTreeMap::new(),
                    found_source,
                ));
            }
        }
        None
    }

    fn resolve_vertex_auth(&self, credential: Option<&Credential>, source: &str) -> Option<Auth> {
        let environment = self.vertex_environment(credential);
        if let Some(credential) = credential.filter(|credential| !credential.key().is_empty()) {
            return Some(Auth::with_api_key(
                credential.key().to_owned(),
                environment,
                BTreeMap::new(),
                source,
            ));
        }
        if let Some(key) = environment
            .get("GOOGLE_CLOUD_API_KEY")
            .filter(|key| !key.is_empty())
        {
            return Some(Auth::with_api_key(
                key.clone(),
                environment,
                BTreeMap::new(),
                "GOOGLE_CLOUD_API_KEY",
            ));
        }

        let has_project = environment
            .get("GOOGLE_CLOUD_PROJECT")
            .is_some_and(|project| !project.is_empty())
            || environment
                .get("GCLOUD_PROJECT")
                .is_some_and(|project| !project.is_empty());
        let has_location = environment
            .get("GOOGLE_CLOUD_LOCATION")
            .is_some_and(|location| !location.is_empty());
        if has_project
            && has_location
            && environment
                .get("GOOGLE_OAUTH_ACCESS_TOKEN")
                .is_some_and(|token| !token.is_empty())
        {
            return Some(Auth::with_api_key(
                AUTHENTICATED_SENTINEL.to_owned(),
                environment,
                BTreeMap::new(),
                "GOOGLE_OAUTH_ACCESS_TOKEN",
            ));
        }
        if has_project && has_location && self.has_vertex_adc_credentials(&environment) {
            return Some(Auth::with_api_key(
                AUTHENTICATED_SENTINEL.to_owned(),
                environment,
                BTreeMap::new(),
                "Application Default Credentials",
            ));
        }
        None
    }

    fn vertex_environment(&self, credential: Option<&Credential>) -> BTreeMap<String, String> {
        let mut environment = credential
            .map(|credential| credential.environment().clone())
            .unwrap_or_default();
        for name in [
            "GOOGLE_CLOUD_API_KEY",
            "GOOGLE_OAUTH_ACCESS_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "GOOGLE_CLOUD_PROJECT",
            "GCLOUD_PROJECT",
            "GOOGLE_CLOUD_LOCATION",
        ] {
            environment
                .entry(name.to_owned())
                .or_insert_with(|| environment_value(&self.environment, name).unwrap_or_default());
        }
        environment.retain(|_, value| !value.is_empty());
        environment
    }

    fn has_vertex_adc_credentials(&self, environment: &BTreeMap<String, String>) -> bool {
        if let Some(path) = environment
            .get("GOOGLE_APPLICATION_CREDENTIALS")
            .filter(|path| !path.is_empty())
        {
            return (self.file_exists)(Path::new(&path));
        }
        let Some(home) = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE")) else {
            return false;
        };
        (self.file_exists)(
            &PathBuf::from(home)
                .join(".config")
                .join("gcloud")
                .join("application_default_credentials.json"),
        )
    }

    fn resolve_meta_auth(
        &self,
        definition: &ProviderDefinition,
        credential: Option<&Credential>,
        source: &str,
    ) -> Option<Auth> {
        let (key, environment, source) = if let Some(credential) =
            credential.filter(|credential| !credential.key().is_empty())
        {
            (
                credential.key().to_owned(),
                credential.environment().clone(),
                source.to_owned(),
            )
        } else {
            let environment_name = definition.env_keys.iter().find_map(|name| {
                environment_value(&self.environment, name).map(|value| (*name, value))
            })?;
            (
                environment_name.1,
                BTreeMap::new(),
                environment_name.0.to_owned(),
            )
        };
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_owned(), Some(format!("Bearer {key}")));
        // Keep the Meta key out of APIKey: Anthropic-shaped request builders
        // otherwise inject x-api-key, which Meta does not accept.
        Some(Auth::without_api_key(environment, headers, source))
    }

    /// Returns API-key environment variables currently present for a provider.
    /// Ambient AWS and Google ADC sources are intentionally omitted. The
    /// variable for a Claude subscription token is listed although nothing
    /// uses it ([`Self::retired_login`]): its value is still a secret.
    pub fn find_environment_keys(&self, provider_id: &str) -> Vec<String> {
        let Some(definition) = provider_definition(provider_id) else {
            return Vec::new();
        };
        let names: &[&str] = if definition.auth_kind == AuthKind::Anthropic {
            &ANTHROPIC_ENVIRONMENT
        } else {
            definition.env_keys
        };
        names
            .iter()
            .filter(|name| environment_value(&self.environment, name).is_some())
            .map(|name| (*name).to_owned())
            .collect()
    }

    /// Reports whether the provider has a usable credential.
    ///
    /// A stored login that has expired counts as not configured here;
    /// [`Self::resolve_auth`] still reports that failure for the provider
    /// itself, so one dead login never hides every other provider.
    pub fn is_configured(&self, provider_id: &str) -> Result<bool, CatalogError> {
        match self.resolve_auth(provider_id) {
            Ok(auth) => Ok(auth.is_some()),
            Err(CatalogError::StoredLoginExpired { .. }) => Ok(false),
            Err(error) => Err(error),
        }
    }

    /// Whether a provider has a credential, decided without running a
    /// `!command` key. [`Self::is_configured`] can run one, which is too
    /// slow for the interface thread: the `/login` picker asks about every
    /// provider at once. A stored login counts while it can be used; one for
    /// a provider GoshCoder has no sign-in for does not, and neither does a
    /// token of a sign-in it no longer performs ([`Self::retired_login`]).
    pub fn has_credential(&self, provider_id: &str) -> bool {
        let Some(definition) = provider_definition(provider_id) else {
            return false;
        };
        if self.retired_holder(provider_id, false).is_some() {
            return false;
        }
        if let Some(store) = &self.credentials
            && let Ok(Some(stored)) = store.read_raw(provider_id)
        {
            return match stored.kind() {
                CredentialKind::ApiKey => true,
                CredentialKind::OAuth => {
                    definition.supports_oauth
                        && matches!(self.resolve_stored_login(provider_id, &stored), Ok(Some(_)))
                }
                CredentialKind::Other(_) => false,
            };
        }
        // Without a stored entry, resolution only consults the environment
        // and the gateway files: nothing that blocks.
        self.is_configured(provider_id).unwrap_or(false)
    }

    /// When the credential resolution selects for a provider belongs to a
    /// subscription sign-in GoshCoder no longer performs, says so: where the
    /// credential is held, that the sign-in is gone and since when, how the
    /// plan is used now, and how to move to the provider's API on purpose.
    ///
    /// This is the reason behind a provider that reads as not configured
    /// while a key for it sits in the environment. The order is
    /// [`Self::resolve_auth`]'s: a stored login is recognised by its type,
    /// and a `!command` key is looked at only once a request has run it.
    pub fn retired_login(&self, provider_id: &str) -> Option<String> {
        self.retired_holder(provider_id, false)
            .map(|(retired, holder)| retired.message(holder))
    }

    /// [`Self::retired_login`] for the environment alone, as
    /// [`Self::resolve_auth_requiring`] reads it for
    /// [`AuthMechanism::Environment`]: past whatever `auth.json` holds.
    pub fn retired_environment_login(&self, provider_id: &str) -> Option<String> {
        self.retired_holder(provider_id, true)
            .map(|(retired, holder)| retired.message(holder))
    }

    /// Where the retired credential [`Self::resolve_auth_with_optional_key`]
    /// stops at is held, if it stops at one. `skip_stored` has that
    /// function's meaning.
    fn retired_holder(
        &self,
        provider_id: &str,
        skip_stored: bool,
    ) -> Option<(&'static RetiredLogin, RetiredHolder)> {
        let retired = RetiredLogin::of(provider_id)?;
        let definition = provider_definition(provider_id)?;
        let stored = self
            .credentials
            .as_ref()
            .filter(|_| !skip_stored)
            .and_then(|store| store.read_raw(provider_id).ok().flatten());
        let stored_login = stored
            .as_ref()
            .is_some_and(|stored| *stored.kind() == CredentialKind::OAuth)
            && !definition.supports_oauth;
        // Through a gateway only a stored login is read; nothing else of the
        // user's is, so nothing else can be in the way.
        if self
            .dynamic()
            .aperture
            .routes
            .get(provider_id)
            .is_some_and(|route| !route.passthrough)
        {
            return stored_login.then_some((retired, RetiredHolder::StoredLogin));
        }
        if stored_login {
            return Some((retired, RetiredHolder::StoredLogin));
        }
        if let Some(stored) = stored {
            if *stored.kind() != CredentialKind::ApiKey {
                return None;
            }
            // Unknown until a request runs the command: not reported.
            let key = self.stored_key_preview(&stored)?;
            if !key.is_empty() {
                return retired
                    .is_token(&key)
                    .then_some((retired, RetiredHolder::StoredKey));
            }
            // A key that resolves to nothing selects nothing; the
            // environment is read next, as in resolution.
        }
        if definition.auth_kind != AuthKind::Anthropic {
            return None;
        }
        let (name, value) = self.anthropic_environment_key()?;
        retired
            .holds_token(name, &value)
            .then_some((retired, RetiredHolder::Variable(name)))
    }

    /// A stored API key's value where it can be had without running
    /// anything: a literal or `$NAME` template as it resolves now, and a
    /// `!command` key only once resolution has run it. `None` is a command
    /// not run yet; an empty value is a key that resolves to nothing.
    fn stored_key_preview(&self, credential: &Credential) -> Option<String> {
        match parse_config_value(credential.key()) {
            ConfigValueReference::Command(command) => lock_unpoisoned(command_cache())
                .get(&command)
                .map(|output| output.clone().unwrap_or_default()),
            ConfigValueReference::Template(parts) => Some(
                resolve_template(&parts, credential.environment(), &self.environment)
                    .unwrap_or_default(),
            ),
        }
    }

    /// The error for a provider that resolved to no credential: the reason,
    /// when it is a sign-in GoshCoder no longer performs.
    fn not_configured(&self, provider_id: &str, skip_stored: bool) -> CatalogError {
        match self.retired_holder(provider_id, skip_stored) {
            Some((retired, holder)) => CatalogError::RetiredLogin {
                provider_id: provider_id.to_owned(),
                message: retired.message(holder),
            },
            None => CatalogError::ProviderNotConfigured {
                provider_id: provider_id.to_owned(),
            },
        }
    }

    /// Returns configured providers in lexical ID order.
    pub fn configured_provider_ids(&self) -> Result<Vec<String>, CatalogError> {
        let mut configured = Vec::new();
        for provider_id in self.provider_ids() {
            if self.is_configured(&provider_id)? {
                configured.push(provider_id);
            }
        }
        Ok(configured)
    }

    /// Resolves `provider/model` directly, or resolves a bare model only when
    /// exactly one configured provider offers it.
    pub fn resolve_model(&self, reference: &str) -> Result<ResolvedModel, CatalogError> {
        if let Some((provider_id, model_id)) = reference.split_once('/') {
            let model = self
                .model(provider_id, model_id)
                .ok_or_else(|| unknown_model(reference))?;
            let auth = self
                .resolve_auth(provider_id)?
                .ok_or_else(|| self.not_configured(provider_id, false))?;
            return Ok(self.resolved_model(model, auth));
        }

        // A bare name is looked for among the models providers list: an
        // agent takes any name, which would make every one a match.
        let mut matches = Vec::new();
        for provider_id in self.configured_provider_ids()? {
            if self.listed_model(&provider_id, reference).is_some() {
                matches.push(provider_id);
            }
        }
        match matches.as_slice() {
            // A provider that lists the model and is unusable only because
            // of a retired sign-in is the answer the user needs.
            [] => Err(self
                .provider_ids()
                .into_iter()
                .filter(|provider_id| self.listed_model(provider_id, reference).is_some())
                .find_map(
                    |provider_id| match self.not_configured(&provider_id, false) {
                        error @ CatalogError::RetiredLogin { .. } => Some(error),
                        _ => None,
                    },
                )
                .unwrap_or_else(|| CatalogError::NoConfiguredProvider {
                    model_id: reference.to_owned(),
                })),
            [provider_id] => {
                let model = self.listed_model(provider_id, reference).ok_or_else(|| {
                    CatalogError::NoConfiguredProvider {
                        model_id: reference.to_owned(),
                    }
                })?;
                let auth = self
                    .resolve_auth(provider_id)?
                    .ok_or_else(|| self.not_configured(provider_id, false))?;
                Ok(self.resolved_model(model, auth))
            }
            _ => Err(CatalogError::AmbiguousModel {
                model_id: reference.to_owned(),
                provider_ids: matches,
            }),
        }
    }

    /// [`Self::resolve_model`] for a `provider/model` reference whose
    /// credential must come from `required`; see
    /// [`Self::resolve_auth_requiring`].
    pub fn resolve_model_requiring(
        &self,
        reference: &str,
        required: AuthMechanism,
    ) -> Result<ResolvedModel, CatalogError> {
        let (provider_id, model_id) = reference
            .split_once('/')
            .ok_or_else(|| unknown_model(reference))?;
        let model = self
            .model(provider_id, model_id)
            .ok_or_else(|| unknown_model(reference))?;
        let auth = self.resolve_auth_requiring(provider_id, required)?;
        Ok(self.resolved_model(model, auth))
    }

    fn resolved_model(&self, model: llm::Model, auth: Auth) -> ResolvedModel {
        let mut effective_headers: AuthHeaders =
            resolve_headers(&model.headers, auth.environment(), &self.environment)
                .into_iter()
                .map(|(name, value)| (name, Some(value)))
                .collect();
        for (name, value) in auth.headers() {
            effective_headers.insert(name.clone(), value.clone());
        }
        ResolvedModel {
            model,
            auth,
            effective_headers,
        }
    }
}

/// The error for a model reference the catalog has no model for, with what
/// became of its provider when that is one this version no longer has.
fn unknown_model(reference: &str) -> CatalogError {
    CatalogError::UnknownModel {
        reference: reference.to_owned(),
        removed: reference
            .split_once('/')
            .and_then(|(provider_id, _)| removed_provider(provider_id)),
    }
}

// ---------------------------------------------------------------------------
// Gateway integrations layered over the embedded snapshot
//
// pi's extensions register and re-register wrapped Provider objects at
// runtime. GoshCoder's catalog is read on demand instead, so the equivalent is
// computed from the integrations' files and cached by their fingerprint: a
// sync, an edit, or a removal is picked up on the next read without a restart.

/// Where the gateway integrations keep their state.
///
/// The paths derive from the catalog's injected environment rather than the
/// process environment, so a test lookup that names no home directory never
/// reads a developer's real configuration.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DynamicPaths {
    /// The agent directory the other paths live under, for integrations that
    /// keep further state there (the pi-compatible `mcp.json`).
    pub agent_dir: Option<PathBuf>,
    pub omniroute: Option<PathBuf>,
    /// `OMNIROUTE_URL`: overrides the server in `omniroute.json`, and stands
    /// in for the file when there is none, as in the upstream extension.
    pub omniroute_url: Option<String>,
    /// `OMNIROUTE_INCLUDE_MODELS`/`OMNIROUTE_EXCLUDE_MODELS`: replace the
    /// file's model globs for this process without being written to it.
    pub omniroute_filters: omniroute::FilterOverrides,
    pub aperture: Option<PathBuf>,
    pub aperture_cache: Option<PathBuf>,
    /// The models each driven coding agent last said it offers
    /// ([`crate::agents::note_models`]).
    pub agent_models: Option<PathBuf>,
}

impl DynamicPaths {
    /// Reads no gateway state at all.
    pub fn disabled() -> Self {
        Self::default()
    }

    /// The standard layout beneath one agent directory.
    pub fn for_agent_dir(agent_dir: &Path) -> Self {
        Self {
            agent_dir: Some(agent_dir.to_path_buf()),
            omniroute: Some(config::omni_route_path_in(agent_dir)),
            omniroute_url: None,
            omniroute_filters: omniroute::FilterOverrides::default(),
            aperture: Some(config::aperture_path_in(agent_dir)),
            aperture_cache: Some(config::aperture_cache_path_in(agent_dir)),
            agent_models: Some(config::agent_models_path_in(agent_dir)),
        }
    }

    /// Sets (or clears) the `OMNIROUTE_URL` override.
    #[must_use]
    pub fn with_omniroute_url(mut self, url: Option<String>) -> Self {
        self.omniroute_url = url.filter(|url| !url.trim().is_empty());
        self
    }

    fn from_environment(environment: &EnvironmentLookup) -> Self {
        let omniroute_url = environment_value(environment, omniroute::ENV_SERVER_URL);
        let omniroute_filters =
            omniroute::FilterOverrides::from_lookup(|name| environment_value(environment, name));
        let override_dir = environment_value(environment, config::ENV_AGENT_DIR);
        let home = environment_value(environment, "HOME")
            .or_else(|| environment_value(environment, "USERPROFILE"));
        let paths = if override_dir.is_none() && home.is_none() {
            Self::disabled()
        } else {
            Self::for_agent_dir(&config::agent_dir_from(
                override_dir.as_deref().map(OsStr::new),
                home.as_deref().map(Path::new),
            ))
        };
        Self {
            omniroute_filters,
            ..paths.with_omniroute_url(omniroute_url)
        }
    }

    fn fingerprint(&self) -> DynamicFingerprint {
        DynamicFingerprint(
            [
                &self.omniroute,
                &self.aperture,
                &self.aperture_cache,
                &self.agent_models,
            ]
            .into_iter()
            .map(|path| file_fingerprint(path.as_deref()))
            .collect(),
        )
    }
}

/// Modification time and size of each backing file; enough to notice a sync
/// or an edit between two reads without parsing anything.
#[derive(Clone, Debug, Eq, PartialEq)]
struct DynamicFingerprint(Vec<Option<(SystemTime, u64)>>);

fn file_fingerprint(path: Option<&Path>) -> Option<(SystemTime, u64)> {
    let metadata = fs::metadata(path?).ok()?;
    Some((
        metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
        metadata.len(),
    ))
}

/// Models served by one gateway, replacing a provider's embedded list.
#[derive(Clone, Debug, Default)]
struct GatewayModels {
    base_url: String,
    models: Vec<llm::Model>,
}

struct DynamicLayer {
    fingerprint: DynamicFingerprint,
    omni: Option<GatewayModels>,
    dedicated: Option<GatewayModels>,
    aperture: aperture::ApertureState,
    /// Driven coding agents' models, for the providers whose agent has
    /// listed some.
    agents: BTreeMap<String, Vec<llm::Model>>,
}

impl DynamicLayer {
    /// The live model list for a provider whose catalog is fetched rather
    /// than bundled, when one has been fetched.
    fn live_models(&self, provider_id: &str) -> Option<&Vec<llm::Model>> {
        self.agents.get(provider_id)
    }
}

/// The provider that serves, over its API, the models a driven agent runs.
/// GitHub Copilot CLI has none: its models are other vendors', served by
/// GitHub under its own names and sizes.
fn agent_api_provider(provider_id: &str) -> Option<&'static str> {
    match provider_id {
        crate::agents_muse::PROVIDER_ID => Some("meta"),
        crate::agents_codex::PROVIDER_ID => Some("openai"),
        crate::agents_claude::PROVIDER_ID => Some("anthropic"),
        crate::agents_acp::PROVIDER_ID => Some("google"),
        crate::agents_acp::KIMI_PROVIDER_ID => Some("kimi-coding"),
        crate::agents_acp::VIBE_PROVIDER_ID => Some("mistral"),
        crate::agents_acp::OPENCODE_PROVIDER_ID => Some("opencode"),
        crate::agents_acp::GROK_PROVIDER_ID => Some("xai"),
        _ => None,
    }
}

/// Whether a model name can be handed to a coding agent as it stands: a
/// short word of the characters model names are made of, beginning with a
/// letter or digit so that no agent reads it as an option.
fn passable_model_name(name: &str) -> bool {
    name.len() <= 200
        && name.starts_with(|first: char| first.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:-[]/@+".contains(c))
}

/// A driven agent's models once it has listed them: its `default` entry,
/// then what it listed, in its order. A listed model the bundled catalog
/// knows keeps what the catalog says of it; any other is the default entry
/// under the agent's id and name for it, since that is all the agent says.
fn agent_models(data: &BuiltinData, paths: &DynamicPaths) -> BTreeMap<String, Vec<llm::Model>> {
    let Some(path) = paths.agent_models.as_deref() else {
        return BTreeMap::new();
    };
    crate::agents::noted_models(path)
        .into_iter()
        .filter_map(|(provider_id, listed)| {
            let definition = provider_definition(&provider_id)?;
            if definition.auth_kind != AuthKind::Agent || listed.is_empty() {
                return None;
            }
            let bundled = data.models.get(&provider_id)?;
            let default = bundled.get(crate::agents::DEFAULT_MODEL)?;
            // The same model reached over the vendor's API: how large its
            // context is does not depend on the way to it.
            let over_api = agent_api_provider(&provider_id)
                .and_then(|api_provider| data.models.get(api_provider));
            let mut models = vec![default.clone()];
            for (id, name) in listed {
                if models.iter().any(|model| model.id == id) {
                    continue;
                }
                let model = bundled.get(&id).cloned().unwrap_or_else(|| {
                    let sized = over_api.and_then(|models| models.get(&id));
                    llm::Model {
                        context_window: sized
                            .map_or(default.context_window, |sized| sized.context_window),
                        max_tokens: sized.map_or(default.max_tokens, |sized| sized.max_tokens),
                        reasoning: sized.map_or(default.reasoning, |sized| sized.reasoning),
                        thinking_level_map: sized
                            .filter(|sized| !sized.thinking_level_map.is_empty())
                            .map_or_else(
                                || default.thinking_level_map.clone(),
                                |sized| sized.thinking_level_map.clone(),
                            ),
                        id,
                        name,
                        ..default.clone()
                    }
                });
                models.push(model);
            }
            Some((provider_id, models))
        })
        .collect()
}

fn build_dynamic_layer(
    data: &BuiltinData,
    paths: &DynamicPaths,
    fingerprint: DynamicFingerprint,
    aperture_base_url: Option<String>,
) -> DynamicLayer {
    // Unconfigured and malformed both leave the catalog untouched; the
    // `/omni` and `/aperture` commands surface malformed files explicitly.
    let omni = match (paths.omniroute.as_deref(), paths.omniroute_url.as_deref()) {
        (Some(path), url) => omniroute::Config::load_effective(path, url).ok(),
        (None, Some(url)) => omniroute::Config::new(url).ok(),
        (None, None) => None,
    }
    .map(|config| GatewayModels {
        base_url: config.api_base_url(),
        models: config
            .live_catalog_with(&paths.omniroute_filters)
            .models
            .iter()
            .map(omni_live_model)
            .collect(),
    });
    let aperture = paths
        .aperture
        .as_deref()
        .and_then(|path| aperture::load_config(path).ok())
        .map(|mut config| {
            config.apply_base_url_override(aperture_base_url.as_deref());
            let cache = paths
                .aperture_cache
                .as_deref()
                .and_then(|path| aperture::load_cache(path).ok());
            aperture::build_aperture_state(&config, cache.as_ref(), |provider_id| {
                native_provider_info(data, provider_id)
            })
        })
        .unwrap_or_default();
    let dedicated =
        (aperture.configured && aperture.resolved.dedicated_enabled).then(|| GatewayModels {
            base_url: aperture::provider_base_url(&aperture.resolved.base_url),
            models: aperture.dedicated_models.clone(),
        });
    let agents = agent_models(data, paths);
    DynamicLayer {
        fingerprint,
        omni,
        dedicated,
        aperture,
        agents,
    }
}

/// The immutable local facts a proxy plan is built from, taken from the
/// embedded snapshot before any gateway rewrite can influence them.
fn native_provider_info(
    data: &BuiltinData,
    provider_id: &str,
) -> Option<aperture::NativeProviderInfo> {
    let models = data.models.get(provider_id)?;
    let first = models.values().next()?;
    let base_url = provider_definition(provider_id)
        .map(|definition| definition.base_url)
        .filter(|base_url| !base_url.is_empty())
        .map_or_else(|| first.base_url.clone(), str::to_owned);
    Some(aperture::NativeProviderInfo {
        api: first.api.clone(),
        base_url,
        model_ids: models.keys().cloned().collect(),
    })
}

/// Converts a synchronized OmniRoute model into the catalog shape. Field by
/// field rather than through JSON so a negative tier threshold cannot fail
/// the whole provider.
fn omni_live_model(live: &omniroute::LiveModel) -> llm::Model {
    llm::Model {
        id: live.id.clone(),
        name: live.name.clone(),
        api: live.api.clone(),
        provider: live.provider.clone(),
        base_url: live.base_url.clone(),
        reasoning: live.reasoning,
        thinking_level_map: live.thinking_level_map.clone(),
        input: live.input.clone(),
        cost: llm::ModelCost {
            rates: omni_cost_rates(&live.cost.rates),
            tiers: live
                .cost
                .tiers
                .iter()
                .map(|tier| llm::ModelCostTier {
                    rates: omni_cost_rates(&tier.rates),
                    input_tokens_above: u64::try_from(tier.input_tokens_above).unwrap_or(0),
                })
                .collect(),
        },
        context_window: live.context_window,
        max_tokens: live.max_tokens,
        sampling_params: None,
        headers: BTreeMap::new(),
        compat: None,
    }
}

fn omni_cost_rates(rates: &omniroute::ModelCostRates) -> llm::ModelCostRates {
    llm::ModelCostRates {
        input: rates.input,
        output: rates.output,
        cache_read: rates.cache_read,
        cache_write: rates.cache_write,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        fs, process,
        sync::{Arc, atomic::AtomicU64, mpsc},
    };

    static TEST_SEQUENCE: AtomicU64 = AtomicU64::new(0);
    static COMMAND_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn test_environment(values: &[(&str, &str)]) -> EnvironmentLookup {
        let values: BTreeMap<String, String> = values
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
            .collect();
        Arc::new(move |name| values.get(name).cloned())
    }

    fn test_catalog(values: &[(&str, &str)]) -> Catalog {
        Catalog::with_environment_and_file_exists(
            None,
            test_environment(values),
            Arc::new(|_| false),
        )
        .expect("embedded catalog loads")
    }

    fn gateway_catalog(agent_dir: &Path, values: &[(&str, &str)]) -> Catalog {
        test_catalog(values).with_dynamic_paths(DynamicPaths::for_agent_dir(agent_dir))
    }

    fn write_omni_config(agent_dir: &Path, model_ids: &[&str]) {
        let config = omniroute::Config {
            server_url: "http://127.0.0.1:20999".to_owned(),
            models: model_ids
                .iter()
                .map(|id| omniroute::Model {
                    id: (*id).to_owned(),
                    tool_calling: Some(*id != "chat-only"),
                    ..omniroute::Model::default()
                })
                .collect(),
            ..omniroute::Config::default()
        };
        config
            .save(config::omni_route_path_in(agent_dir))
            .expect("write omniroute.json");
    }

    fn aperture_gateway_config() -> aperture::Config {
        aperture::Config {
            base_url: "http://127.0.0.1:20998".to_owned(),
            onboarding_done: Some(true),
            ..aperture::Config::default()
        }
    }

    #[test]
    fn keys_that_will_be_interpreted_are_flagged() {
        assert!(interpreted_key_note("sk-ant-api03-abc_DEF-123").is_none());
        assert!(
            interpreted_key_note("!op read op://vault/key")
                .is_some_and(|note| note.contains("command"))
        );
        assert!(interpreted_key_note("abc$def").is_some_and(|note| note.contains("$$")));
        // The documented escapes resolve to the literal characters.
        let none = BTreeMap::new();
        let lookup: EnvironmentLookup = Arc::new(|_| None);
        assert_eq!(
            resolve_config_value_uncached("abc$$def", &none, &lookup).as_deref(),
            Some("abc$def")
        );
        assert_eq!(
            resolve_config_value_uncached("$!bang", &none, &lookup).as_deref(),
            Some("!bang")
        );
    }

    #[test]
    fn a_lookup_without_a_home_directory_reads_no_gateway_state() {
        let catalog = test_catalog(&[]);
        assert_eq!(catalog.dynamic_paths, DynamicPaths::disabled());
        let omni = catalog.provider("omni").expect("omni is a known provider");
        assert_eq!(omni.base_url, "http://127.0.0.1:20128/v1");
        assert!(catalog.aperture_state().is_none());
    }

    #[test]
    fn gateway_paths_follow_the_agent_dir_of_the_injected_environment() {
        let catalog = test_catalog(&[(config::ENV_AGENT_DIR, "/tmp/goshcoder-agent")]);
        assert_eq!(
            catalog.dynamic_paths,
            DynamicPaths::for_agent_dir(Path::new("/tmp/goshcoder-agent"))
        );
        let from_home = test_catalog(&[("HOME", "/home/someone")]);
        assert_eq!(
            from_home.dynamic_paths.omniroute,
            Some(PathBuf::from(
                "/home/someone/.goshcoder/agent/omniroute.json"
            ))
        );
    }

    #[test]
    fn omni_provider_serves_the_synchronized_gateway_models() {
        let agent_dir = test_directory("omni");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        write_omni_config(&agent_dir, &["gpt-x", "chat-only"]);
        let catalog = gateway_catalog(&agent_dir, &[("OMNIROUTE_API_KEY", "omni-key")]);

        let omni = catalog.provider("omni").expect("omni provider");
        assert_eq!(omni.base_url, "http://127.0.0.1:20999/v1");
        let ids = omni
            .models()
            .iter()
            .map(|model| model.id.clone())
            .collect::<Vec<_>>();
        let expected = omniroute::AUTO_MODELS
            .iter()
            .copied()
            .chain(["gpt-x", "chat-only"])
            .collect::<Vec<_>>();
        assert_eq!(ids, expected, "routing aliases precede the synced models");
        let auto = catalog.model("omni", "auto/coding").expect("routing alias");
        assert!(auto.reasoning);
        assert_eq!(auto.input, ["text", "image"]);
        let chat_only = catalog.model("omni", "chat-only").expect("dynamic lookup");
        assert_eq!(chat_only.api, omniroute::PROMPT_TOOLS_API);
        assert_eq!(chat_only.provider, "omni");
        assert_eq!(chat_only.base_url, "http://127.0.0.1:20999/v1");
        assert_eq!(chat_only.context_window, omniroute::DEFAULT_CONTEXT_WINDOW);

        let resolved = catalog.resolve_model("omni/gpt-x").expect("resolves");
        assert_eq!(resolved.model.api, omniroute::OPENAI_COMPLETIONS_API);
        assert_eq!(resolved.auth.api_key(), Some("omni-key"));
        assert!(
            catalog.resolve_model("omni/unknown").is_err(),
            "models absent from the synchronized config stay unknown"
        );

        // A later sync changes the file; the next read must see it without
        // any explicit invalidation.
        write_omni_config(&agent_dir, &["gpt-x", "chat-only", "third-model"]);
        assert!(catalog.model("omni", "third-model").is_some());
        fs::remove_dir_all(&agent_dir).ok();
    }

    #[test]
    fn a_configured_omni_gateway_needs_no_key() {
        let agent_dir = test_directory("omni-public");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        let unconfigured = gateway_catalog(&agent_dir, &[]);
        assert!(
            unconfigured
                .resolve_auth("omni")
                .expect("resolution succeeds")
                .is_none(),
            "without omniroute.json the provider stays unconfigured"
        );

        write_omni_config(&agent_dir, &["gpt-x"]);
        let public = gateway_catalog(&agent_dir, &[]);
        let auth = public
            .resolve_auth("omni")
            .expect("resolution succeeds")
            .expect("a configured gateway resolves");
        assert_eq!(auth.api_key(), Some(omniroute::PUBLIC_API_KEY));
        let resolved = public.resolve_model("omni/gpt-x").expect("resolves");
        assert_eq!(resolved.auth.api_key(), Some(omniroute::PUBLIC_API_KEY));

        // A real key, from the environment or auth.json, still wins.
        let keyed = gateway_catalog(&agent_dir, &[("OMNIROUTE_API_KEY", "secret")]);
        assert_eq!(
            keyed
                .resolve_auth("omni")
                .expect("resolution succeeds")
                .and_then(|auth| auth.api_key().map(str::to_owned)),
            Some("secret".to_owned())
        );
        fs::remove_dir_all(&agent_dir).ok();
    }

    #[test]
    fn omniroute_url_overrides_the_file_and_stands_in_for_it() {
        let agent_dir = test_directory("omni-env");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        let environment = [
            (
                config::ENV_AGENT_DIR,
                agent_dir.to_str().expect("utf-8 path"),
            ),
            (
                omniroute::ENV_SERVER_URL,
                "http://gateway.internal:20128/v1/",
            ),
        ];
        let catalog = test_catalog(&environment);
        assert_eq!(
            catalog.dynamic_paths().omniroute_url.as_deref(),
            Some("http://gateway.internal:20128/v1/")
        );

        // No file yet: the override alone configures the provider with the
        // routing aliases, exactly like the extension with OMNIROUTE_URL set.
        let omni = catalog.provider("omni").expect("omni provider");
        assert_eq!(omni.base_url, "http://gateway.internal:20128/v1");
        assert_eq!(omni.models().len(), omniroute::AUTO_MODELS.len());
        assert!(
            catalog
                .resolve_auth("omni")
                .expect("resolution succeeds")
                .is_some()
        );

        // With a file, the models come from it but the server is overridden.
        write_omni_config(&agent_dir, &["gpt-x"]);
        let model = catalog.model("omni", "gpt-x").expect("synced model");
        assert_eq!(model.base_url, "http://gateway.internal:20128/v1");

        let without_home = test_catalog(&[(omniroute::ENV_SERVER_URL, "http://gw:1")]);
        assert_eq!(
            without_home
                .provider("omni")
                .expect("omni provider")
                .base_url,
            "http://gw:1/v1",
            "the override works even when no agent directory can be derived"
        );
        fs::remove_dir_all(&agent_dir).ok();
    }

    #[test]
    fn dedicated_aperture_provider_comes_from_the_cache_and_counts_as_configured() {
        let agent_dir = test_directory("aperture-dedicated");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        let configuration = aperture_gateway_config();
        aperture::save_config(config::aperture_path_in(&agent_dir), &configuration)
            .expect("write aperture.json");
        let resolved = configuration.resolve();
        let gateway = aperture::gateway_url(&resolved.base_url);
        let dedicated_model = llm::Model {
            id: "anthropic/claude-sonnet-5".to_owned(),
            name: "Claude Sonnet 5".to_owned(),
            api: "anthropic-messages".to_owned(),
            provider: aperture::DEDICATED_PROVIDER_ID.to_owned(),
            base_url: aperture::provider_base_url(&resolved.base_url),
            context_window: 200_000,
            max_tokens: 64_000,
            ..llm::Model::default()
        };
        let cache = aperture::new_cache(
            aperture::build_catalog_key(&gateway, &resolved),
            std::slice::from_ref(&dedicated_model),
            &[],
        );
        aperture::save_cache(config::aperture_cache_path_in(&agent_dir), &cache)
            .expect("write cache");

        let catalog = gateway_catalog(&agent_dir, &[]);
        let provider = catalog.provider("aperture").expect("aperture provider");
        assert_eq!(provider.base_url, "http://127.0.0.1:20998/v1");
        assert_eq!(provider.models().len(), 1);
        assert!(catalog.is_configured("aperture").expect("auth lookup"));
        let resolved_model = catalog
            .resolve_model("aperture/anthropic/claude-sonnet-5")
            .expect("dedicated model resolves");
        assert_eq!(
            resolved_model.auth.api_key(),
            Some(APERTURE_PLACEHOLDER_KEY)
        );
        assert_eq!(resolved_model.auth.source(), "aperture gateway");

        // The request path strips the catalog prefix for path-embedding APIs
        // and adds the provenance headers.
        let request_model = catalog.aperture_request_model(&resolved_model.model, "session-1");
        assert_eq!(
            request_model
                .headers
                .get("x-session-id")
                .map(String::as_str),
            Some("session-1")
        );
        assert_eq!(
            request_model.headers.get("Referer").map(String::as_str),
            Some(aperture::APERTURE_REFERER)
        );

        // A cache built for a different gateway selection is ignored.
        let stale = aperture::new_cache("other-key", std::slice::from_ref(&dedicated_model), &[]);
        aperture::save_cache(config::aperture_cache_path_in(&agent_dir), &stale)
            .expect("write stale cache");
        assert!(
            catalog
                .provider("aperture")
                .expect("provider")
                .models()
                .is_empty()
        );
        assert!(catalog.is_configured("aperture").expect("auth lookup"));
        fs::remove_dir_all(&agent_dir).ok();
    }

    #[test]
    fn proxied_provider_is_rerouted_through_the_gateway_with_placeholder_auth() {
        let agent_dir = test_directory("aperture-proxy");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        let mut configuration = aperture_gateway_config();
        configuration.proxy = Some(aperture::ProxyConfig {
            enabled: Some(true),
            upstream_providers: Some(vec![aperture::ProxiedProviderConfig {
                id: "openai".to_owned(),
                ..aperture::ProxiedProviderConfig::default()
            }]),
        });
        aperture::save_config(config::aperture_path_in(&agent_dir), &configuration)
            .expect("write aperture.json");

        let catalog = gateway_catalog(&agent_dir, &[]);
        let native = test_catalog(&[])
            .provider("openai")
            .expect("openai provider");
        let proxied = catalog.provider("openai").expect("openai provider");
        assert_ne!(proxied.base_url, native.base_url);
        assert!(proxied.base_url.starts_with("http://127.0.0.1:20998"));
        assert_eq!(proxied.models().len(), native.models().len());
        assert!(
            proxied
                .models()
                .iter()
                .all(|model| model.base_url == proxied.base_url),
            "every proxied model carries the gateway URL"
        );
        let first = &native.models()[0];
        let routed = catalog.model("openai", &first.id).expect("model lookup");
        assert_eq!(routed.base_url, proxied.base_url);
        assert_eq!(routed.id, first.id, "the picker keeps bare model ids");

        // No local key is needed once the gateway injects one.
        let auth = catalog
            .resolve_auth("openai")
            .expect("lookup")
            .expect("configured");
        assert_eq!(auth.api_key(), Some(APERTURE_PLACEHOLDER_KEY));
        assert_eq!(auth.source(), "aperture proxy");
        let unrouted = catalog.resolve_auth("mistral").expect("lookup");
        assert!(
            unrouted.is_none(),
            "other providers still need their own key"
        );

        let request_model = catalog.aperture_request_model(&routed, "session-2");
        assert_eq!(
            request_model.id,
            aperture::qualify_model_id("openai", &routed.api, &routed.id)
        );
        let untouched = catalog.model("mistral", "mistral-large-latest");
        if let Some(untouched) = untouched {
            assert!(matches!(
                catalog.aperture_request_model(&untouched, "session-2"),
                Cow::Borrowed(_)
            ));
        }
        fs::remove_dir_all(&agent_dir).ok();
    }

    #[test]
    fn aperture_base_url_env_overrides_the_gateway_and_legacy_bare_ids_resolve() {
        let agent_dir = test_directory("aperture-env");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        let configuration = aperture_gateway_config();
        aperture::save_config(config::aperture_path_in(&agent_dir), &configuration)
            .expect("write aperture.json");
        let mut overridden = configuration.clone();
        overridden.apply_base_url_override(Some("127.0.0.1:20997"));
        let resolved = overridden.resolve();
        let gateway = aperture::gateway_url(&resolved.base_url);
        assert_eq!(gateway, "http://127.0.0.1:20997");
        let gemini = llm::Model {
            id: "google/gemini-2.5-pro".to_owned(),
            api: "google-generative-ai".to_owned(),
            provider: aperture::DEDICATED_PROVIDER_ID.to_owned(),
            base_url: format!("{gateway}/v1beta"),
            ..llm::Model::default()
        };
        let cache = aperture::new_cache(
            aperture::build_catalog_key(&gateway, &resolved),
            std::slice::from_ref(&gemini),
            &[],
        );
        aperture::save_cache(config::aperture_cache_path_in(&agent_dir), &cache)
            .expect("write cache");

        let catalog = gateway_catalog(&agent_dir, &[("APERTURE_BASE_URL", "127.0.0.1:20997")]);
        let provider = catalog.provider("aperture").expect("aperture provider");
        assert_eq!(provider.base_url, "http://127.0.0.1:20997/v1");
        assert_eq!(provider.models().len(), 1);
        // A session saved while path-API catalog ids were bare still resolves.
        let legacy = catalog
            .model("aperture", "gemini-2.5-pro")
            .expect("bare legacy id");
        assert_eq!(legacy.id, "google/gemini-2.5-pro");
        assert!(catalog.model("aperture", "gemini-unknown").is_none());

        // Without the override the configured gateway is used, whose catalog
        // key this cache does not match.
        let configured = gateway_catalog(&agent_dir, &[]);
        let provider = configured.provider("aperture").expect("aperture provider");
        assert_eq!(provider.base_url, "http://127.0.0.1:20998/v1");
        assert!(provider.models().is_empty());
        fs::remove_dir_all(&agent_dir).ok();
    }

    fn test_directory(label: &str) -> PathBuf {
        let sequence = TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!(
            "goshcoder-catalog-{label}-{}-{sequence}",
            process::id()
        ))
    }

    #[test]
    fn merges_extra_models_and_overrides_deterministically() {
        let generated = json!({
            "example": {
                "model": {
                    "id": "model",
                    "name": "generated",
                    "api": "openai-completions",
                    "provider": "example",
                    "baseUrl": "https://example.test/v1",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {"input": 1},
                    "contextWindow": 1,
                    "maxTokens": 1,
                    "compat": {"protocolSpecific": true}
                }
            }
        })
        .to_string();
        let extras = json!({
            "example": {
                "model": {
                    "id": "model",
                    "name": "must-not-shadow-generated",
                    "api": "openai-completions",
                    "provider": "example",
                    "baseUrl": "https://example.test/v1",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {},
                    "contextWindow": 1,
                    "maxTokens": 1
                },
                "extra": {
                    "id": "extra",
                    "name": "extra model",
                    "api": "openai-completions",
                    "provider": "example",
                    "baseUrl": "https://example.test/v1",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {},
                    "contextWindow": 2,
                    "maxTokens": 2
                }
            }
        })
        .to_string();
        let overrides = json!({
            "example": {
                "model": {
                    "name": "overridden",
                    "cost": {"input": 2, "output": 3}
                }
            }
        })
        .to_string();

        let merged =
            merge_catalog_documents(&generated, &extras, &overrides, "{}").expect("merge catalog");
        let models = merged.models.get("example").expect("provider");
        assert_eq!(
            models.keys().cloned().collect::<Vec<_>>(),
            vec!["extra", "model"]
        );
        let model = models.get("model").expect("generated model");
        assert_eq!(model.name, "overridden");
        assert_eq!(model.cost.rates.input, 2.0);
        assert_eq!(model.cost.rates.output, 3.0);
        assert_eq!(
            merged
                .raw_compat
                .get("example")
                .and_then(|models| models.get("model")),
            Some(&json!({"protocolSpecific": true}))
        );

        let forbidden = json!({"example": {"model": {"id": "replacement"}}}).to_string();
        assert!(merge_catalog_documents(&generated, &extras, &forbidden, "{}").is_err());

        // A retired model leaves the catalog; retiring one that is not there
        // is an error, not a silent no-op.
        let retired = json!({"example": {"extra": "shut down 2026-12-01 (provider page)"}});
        let merged = merge_catalog_documents(&generated, &extras, &overrides, &retired.to_string())
            .expect("merge catalog");
        assert_eq!(
            merged.models["example"].keys().cloned().collect::<Vec<_>>(),
            vec!["model"]
        );
        let unknown = json!({"example": {"no-such-model": "typo"}}).to_string();
        assert!(merge_catalog_documents(&generated, &extras, &overrides, &unknown).is_err());

        // pi's catalog still lists the providers this version removed. Their
        // models are dropped whole, and the hand-maintained files may not
        // bring one back or correct one.
        let model = |provider: &str| {
            json!({
                "model": {
                    "id": "model",
                    "name": "generated",
                    "api": "openai-completions",
                    "provider": provider,
                    "baseUrl": "https://example.test/v1",
                    "reasoning": false,
                    "input": ["text"],
                    "cost": {},
                    "contextWindow": 1,
                    "maxTokens": 1
                }
            })
        };
        for removed in ["meta-muse", "grok-cli", "openai-codex", "github-copilot"] {
            let upstream = json!({"example": model("example"), removed: model(removed)});
            let merged = merge_catalog_documents(&upstream.to_string(), "{}", "{}", "{}")
                .expect("merge catalog");
            assert_eq!(
                merged.models.keys().cloned().collect::<Vec<_>>(),
                ["example"],
                "{removed}"
            );
            let named = json!({removed: model(removed)}).to_string();
            let patch = json!({removed: {"model": {"name": "patched"}}}).to_string();
            let retire = json!({removed: {"model": "gone"}}).to_string();
            for (extras, overrides, retired) in [
                (named.as_str(), "{}", "{}"),
                ("{}", patch.as_str(), "{}"),
                ("{}", "{}", retire.as_str()),
            ] {
                assert!(
                    merge_catalog_documents(&upstream.to_string(), extras, overrides, retired)
                        .is_err(),
                    "{removed}"
                );
            }
        }
    }

    #[test]
    fn embedded_catalog_includes_overrides_and_defensive_model_copies() {
        let catalog = test_catalog(&[]);
        let sol = catalog
            .model("openai", "gpt-5.6-sol")
            .expect("overridden OpenAI model");
        assert_eq!(sol.context_window, 1_050_000);
        // OpenAI's standard price (developers.openai.com pricing,
        // 2026-12-08); pi's table still has 4.
        assert_eq!(sol.cost.rates.input, 5.0);

        let provider = catalog.provider("openai").expect("OpenAI provider");
        let mut models = provider.models();
        let original_name = models.first().expect("at least one model").name.clone();
        models.first_mut().expect("at least one model").name = "tampered".to_owned();
        let fresh = catalog
            .provider("openai")
            .expect("OpenAI provider")
            .models()
            .into_iter()
            .next()
            .expect("at least one model");
        assert_eq!(fresh.name, original_name);

        assert!(
            catalog.model("anthropic", "claude-mythos-5").is_some(),
            "catalog_extra.json model should be available"
        );
    }

    #[test]
    fn mistral_api_key_configures_native_conversations_models() {
        let catalog = test_catalog(&[("MISTRAL_API_KEY", "test-mistral-key")]);
        assert!(
            catalog
                .configured_provider_ids()
                .expect("configured providers")
                .contains(&"mistral".to_owned())
        );

        let model = catalog
            .provider("mistral")
            .expect("Mistral provider")
            .models()
            .into_iter()
            .find(|model| model.api == "mistral-conversations")
            .expect("Mistral Conversations model in embedded catalog");
        let resolved = catalog
            .resolve_model(&format!("mistral/{}", model.id))
            .expect("resolve configured Mistral model");
        assert_eq!(resolved.model.api, "mistral-conversations");
        assert_eq!(resolved.auth().api_key(), Some("test-mistral-key"));
    }

    #[test]
    fn config_values_expand_templates_without_caching_environment_reads() {
        let lookup =
            test_environment(&[("LEFT", "left"), ("RIGHT", "right"), ("SCOPED", "process")]);
        let scoped = BTreeMap::from([("SCOPED".to_owned(), "credential".to_owned())]);

        assert_eq!(
            resolve_config_value("${LEFT}_$RIGHT", &BTreeMap::new(), &lookup).as_deref(),
            Some("left_right")
        );
        assert_eq!(
            resolve_config_value("$$LEFT-$!literal", &BTreeMap::new(), &lookup).as_deref(),
            Some("$LEFT-!literal")
        );
        assert_eq!(
            resolve_config_value("$SCOPED", &scoped, &lookup).as_deref(),
            Some("credential")
        );
        assert_eq!(
            resolve_config_value("$MISSING", &BTreeMap::new(), &lookup),
            None
        );
        assert_eq!(
            config_value_environment_name("$LEFT").as_deref(),
            Some("LEFT")
        );
        assert_eq!(
            config_value_environment_names("${LEFT}-$RIGHT-$LEFT"),
            vec!["LEFT", "RIGHT"]
        );
        assert_eq!(
            missing_config_value_environment_names("$LEFT-$MISSING", &BTreeMap::new(), &lookup),
            vec!["MISSING"]
        );
        assert!(is_config_value_configured(
            "!this-command-is-not-run-during-configuration-check",
            &BTreeMap::new(),
            &lookup
        ));
    }

    #[cfg(unix)]
    #[test]
    fn command_config_values_are_trimmed_and_cached() {
        let _test_lock = lock_unpoisoned(&COMMAND_TEST_LOCK);
        clear_config_value_cache();
        let directory = test_directory("command-cache");
        fs::create_dir_all(&directory).expect("create temp directory");
        let counter = directory.join("counter");
        fs::write(&counter, "0").expect("create counter");
        let quoted = format!("'{}'", counter.to_string_lossy().replace('\'', "'\"'\"'"));
        let command = format!(
            "!count=$(cat {quoted}); echo $((count + 1)) > {quoted}; printf '  cached value  '"
        );
        let empty = BTreeMap::new();
        let lookup = test_environment(&[]);

        assert_eq!(
            resolve_config_value(&command, &empty, &lookup).as_deref(),
            Some("cached value")
        );
        assert_eq!(
            resolve_config_value(&command, &empty, &lookup).as_deref(),
            Some("cached value")
        );
        assert_eq!(
            fs::read_to_string(&counter)
                .expect("read counter")
                .trim()
                .to_owned(),
            "1"
        );

        clear_config_value_cache();
        fs::remove_dir_all(directory).expect("remove temp directory");
    }

    #[test]
    fn credential_store_preserves_unknown_fields_and_secures_auth_file() {
        let directory = test_directory("auth-store");
        fs::create_dir_all(&directory).expect("create temp directory");
        let path = directory.join("auth.json");
        let store = CredentialStore::file(&path);
        let mut credential = Credential::api_key("$TEST_STORED_KEY");
        credential.set_environment("REGION", "test-region");
        credential
            .set_extra("accountId", json!("test-account"))
            .expect("unknown field is accepted");
        store.put("example", credential).expect("write credential");

        let raw = store
            .read_raw("example")
            .expect("read raw credential")
            .expect("credential is present");
        assert_eq!(raw.extra_string("accountId"), Some("test-account"));
        assert_eq!(raw.key(), "$TEST_STORED_KEY");

        let resolved = store
            .read_with_environment(
                "example",
                &test_environment(&[("TEST_STORED_KEY", "resolved")]),
            )
            .expect("read resolved credential")
            .expect("credential is present");
        assert_eq!(resolved.key(), "resolved");
        assert_eq!(resolved.extra_string("accountId"), Some("test-account"));

        let reread = CredentialStore::file(&path)
            .read_raw("example")
            .expect("read persisted credential")
            .expect("credential is present");
        assert_eq!(reread.extra_string("accountId"), Some("test-account"));

        // Unknown fields from another auth.json producer must survive a
        // deserialize/re-serialize cycle, not only fields set through this API.
        fs::write(
            &path,
            r#"{"future-provider":{"type":"api_key","key":"$TEST_STORED_KEY","future":{"nested":true}}}"#,
        )
        .expect("write externally produced auth file");
        let future_store = CredentialStore::file(&path);
        let future = future_store
            .read_raw("future-provider")
            .expect("read future credential")
            .expect("future credential is present");
        assert_eq!(future.extra("future"), Some(&json!({"nested": true})));
        future_store
            .modify("future-provider", Ok)
            .expect("re-serialize future credential");
        let future = future_store
            .read_raw("future-provider")
            .expect("re-read future credential")
            .expect("future credential is present");
        assert_eq!(future.extra("future"), Some(&json!({"nested": true})));

        #[cfg(unix)]
        {
            assert_eq!(
                fs::metadata(&path)
                    .expect("stat auth.json")
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        fs::remove_dir_all(directory).expect("remove temp directory");
    }

    #[test]
    fn auth_resolution_handles_provider_specific_non_oauth_strategies() {
        let anthropic = test_catalog(&[("ANTHROPIC_AUTH_TOKEN", "anthropic-token")]);
        let auth = anthropic
            .resolve_auth("anthropic")
            .expect("resolve auth")
            .expect("Anthropic auth");
        assert_eq!(auth.source(), "ANTHROPIC_AUTH_TOKEN");
        assert_eq!(
            auth.header("Authorization"),
            Some(Some("Bearer anthropic-token"))
        );
        assert_eq!(auth.header("x-api-key"), Some(None));

        let cloudflare = test_catalog(&[
            ("CLOUDFLARE_API_KEY", "cloudflare-key"),
            ("CLOUDFLARE_ACCOUNT_ID", "account"),
            ("CLOUDFLARE_GATEWAY_ID", "gateway"),
        ]);
        let auth = cloudflare
            .resolve_auth("cloudflare-ai-gateway")
            .expect("resolve auth")
            .expect("Cloudflare gateway auth");
        assert_eq!(
            auth.environment()
                .get("CLOUDFLARE_ACCOUNT_ID")
                .map(String::as_str),
            Some("account")
        );
        assert_eq!(
            auth.environment()
                .get("CLOUDFLARE_GATEWAY_ID")
                .map(String::as_str),
            Some("gateway")
        );
        assert_eq!(
            auth.header("cf-aig-authorization"),
            Some(Some("Bearer cloudflare-key"))
        );
        assert_eq!(auth.header("Authorization"), Some(None));

        let profiles = test_directory("bedrock-profile");
        fs::create_dir_all(&profiles).expect("profile directory");
        let credentials_file = profiles.join("credentials");
        fs::write(
            &credentials_file,
            "[default]\naws_access_key_id = AKIDTEST\naws_secret_access_key = secret\n",
        )
        .expect("credentials file");
        let credentials_path = credentials_file.display().to_string();
        let bedrock = test_catalog(&[
            ("AWS_PROFILE", "default"),
            ("AWS_SHARED_CREDENTIALS_FILE", credentials_path.as_str()),
        ]);
        assert!(
            bedrock
                .resolve_auth("amazon-bedrock")
                .expect("resolve auth")
                .expect("ambient Bedrock auth")
                .is_ambient()
        );
        fs::remove_dir_all(&profiles).ok();

        let vertex = Catalog::with_environment_and_file_exists(
            None,
            test_environment(&[
                ("GOOGLE_APPLICATION_CREDENTIALS", "/test/adc.json"),
                ("GOOGLE_CLOUD_PROJECT", "project"),
                ("GOOGLE_CLOUD_LOCATION", "us-central1"),
            ]),
            Arc::new(|path| path == Path::new("/test/adc.json")),
        )
        .expect("catalog");
        assert!(
            vertex
                .resolve_auth("google-vertex")
                .expect("resolve auth")
                .expect("ambient Vertex auth")
                .is_ambient()
        );

        let meta = test_catalog(&[("META_API_KEY", "meta-key")]);
        let auth = meta
            .resolve_auth("meta")
            .expect("resolve auth")
            .expect("Meta auth");
        assert_eq!(auth.api_key(), None);
        assert_eq!(auth.header("Authorization"), Some(Some("Bearer meta-key")));
    }

    #[test]
    fn vertex_prefetched_token_configures_and_resolves_models() {
        let catalog = test_catalog(&[
            ("GOOGLE_OAUTH_ACCESS_TOKEN", "ya29.prefetched"),
            ("GOOGLE_CLOUD_PROJECT", "test-project"),
            ("GOOGLE_CLOUD_LOCATION", "us-central1"),
        ]);
        let auth = catalog
            .resolve_auth("google-vertex")
            .expect("resolve Vertex auth")
            .expect("prefetched token configures Vertex");
        assert!(auth.is_ambient());
        assert_eq!(auth.source(), "GOOGLE_OAUTH_ACCESS_TOKEN");
        assert_eq!(
            auth.environment()
                .get("GOOGLE_OAUTH_ACCESS_TOKEN")
                .map(String::as_str),
            Some("ya29.prefetched")
        );
        assert_eq!(
            catalog
                .configured_provider_ids()
                .expect("configured providers"),
            vec!["google-vertex"]
        );

        let model = catalog
            .provider("google-vertex")
            .expect("Vertex provider")
            .models()
            .into_iter()
            .next()
            .expect("Vertex model");
        let resolved = catalog
            .resolve_model(&format!("google-vertex/{}", model.id))
            .expect("resolve configured Vertex model");
        assert_eq!(
            resolved
                .auth()
                .environment()
                .get("GOOGLE_CLOUD_PROJECT")
                .map(String::as_str),
            Some("test-project")
        );
    }

    /// The one login GoshCoder makes, OpenRouter's, stores the key it
    /// minted. It owns the provider ahead of a key in the environment.
    #[test]
    fn a_stored_login_is_used_ahead_of_an_environment_key() {
        let store = Arc::new(CredentialStore::in_memory());
        store
            .put("openrouter", Credential::oauth("minted-key", "", i64::MAX))
            .expect("store the login");
        let catalog = Catalog::with_environment_and_file_exists(
            Some(store),
            test_environment(&[("OPENROUTER_API_KEY", "ambient-key")]),
            Arc::new(|_| false),
        )
        .expect("catalog");
        let auth = catalog
            .resolve_auth("openrouter")
            .expect("resolve auth")
            .expect("the stored login");
        assert_eq!(auth.source(), "OAuth");
        assert_eq!(auth.api_key(), Some("minted-key"));
        assert!(auth.headers().is_empty());
    }

    #[test]
    fn configured_providers_and_model_references_resolve_deterministically() {
        let catalog = test_catalog(&[
            ("OPENAI_API_KEY", "openai-key"),
            ("GROQ_API_KEY", "groq-key"),
        ]);
        assert_eq!(
            catalog
                .configured_provider_ids()
                .expect("configured providers"),
            vec!["groq", "openai"]
        );

        let model_id = catalog
            .provider("openai")
            .expect("OpenAI provider")
            .models()
            .into_iter()
            .next()
            .expect("OpenAI model")
            .id;
        let qualified = catalog
            .resolve_model(&format!("openai/{model_id}"))
            .expect("qualified model");
        assert_eq!(qualified.model.id, model_id);
        assert_eq!(qualified.auth().source(), "OPENAI_API_KEY");

        let bare = catalog.resolve_model(&model_id).expect("bare model");
        assert_eq!(bare.model.provider, "openai");

        match catalog.resolve_model("openai/not-a-model") {
            Err(CatalogError::UnknownModel { .. }) => {}
            _ => panic!("unknown qualified model should fail"),
        }
    }

    fn catalog_with_store(store: Arc<CredentialStore>, values: &[(&str, &str)]) -> Catalog {
        Catalog::with_environment_and_file_exists(
            Some(store),
            test_environment(values),
            Arc::new(|_| false),
        )
        .expect("catalog")
    }

    #[test]
    fn resolution_names_the_mechanism_each_credential_came_from() {
        let store = Arc::new(CredentialStore::in_memory());
        store
            .put("openrouter", Credential::oauth("access", "", i64::MAX))
            .expect("store the login");
        store
            .put("groq", Credential::api_key("stored-groq"))
            .expect("store API key");
        let catalog = catalog_with_store(
            store,
            &[
                ("OPENROUTER_API_KEY", "ambient-key"),
                ("OPENAI_API_KEY", "openai-key"),
                ("GROQ_API_KEY", "ambient-groq"),
            ],
        );
        let mechanism = |provider: &str| {
            catalog
                .resolve_auth(provider)
                .expect("resolve")
                .map(|auth| auth.mechanism())
        };
        assert_eq!(mechanism("openrouter"), Some(AuthMechanism::OauthLogin));
        assert_eq!(mechanism("groq"), Some(AuthMechanism::StoredKey));
        assert_eq!(mechanism("openai"), Some(AuthMechanism::Environment));
        assert_eq!(mechanism("mistral"), None);
        assert_eq!(
            catalog
                .resolve_auth_with_key("openai", "direct")
                .expect("resolve")
                .map(|auth| auth.mechanism()),
            Some(AuthMechanism::Override)
        );

        // The screen-safe overview agrees with what resolution does, and
        // says when an environment key sits behind a stored credential.
        for provider in ["openrouter", "groq", "openai", "mistral"] {
            assert_eq!(
                catalog.auth_overview(provider).active,
                mechanism(provider),
                "{provider}"
            );
        }
        assert!(catalog.auth_overview("openrouter").environment_shadowed);
        assert!(catalog.auth_overview("groq").environment_shadowed);
        assert!(!catalog.auth_overview("openai").environment_shadowed);
        assert_eq!(
            catalog.auth_overview("openai").environment,
            ["OPENAI_API_KEY"]
        );
    }

    #[test]
    fn a_required_mechanism_is_used_or_refused_and_never_substituted() {
        let store = Arc::new(CredentialStore::in_memory());
        store
            .put("openrouter", Credential::oauth("minted-key", "", i64::MAX))
            .expect("store the login");
        let catalog =
            catalog_with_store(Arc::clone(&store), &[("OPENROUTER_API_KEY", "ambient-key")]);
        let login = catalog
            .resolve_auth_requiring("openrouter", AuthMechanism::OauthLogin)
            .expect("the stored login");
        assert_eq!(login.api_key(), Some("minted-key"));
        // The environment key can be asked for explicitly from behind it.
        let key = catalog
            .resolve_auth_requiring("openrouter", AuthMechanism::Environment)
            .expect("the environment key");
        assert_eq!(key.api_key(), Some("ambient-key"));

        // Logging out leaves the environment key as what ordinary
        // resolution finds. A request pinned to the login is refused.
        store.delete("openrouter").expect("log out");
        assert_eq!(
            catalog
                .resolve_auth("openrouter")
                .expect("resolve")
                .map(|auth| auth.mechanism()),
            Some(AuthMechanism::Environment)
        );
        match catalog.resolve_auth_requiring("openrouter", AuthMechanism::OauthLogin) {
            Err(CatalogError::AuthMechanismMismatch {
                required: AuthMechanism::OauthLogin,
                actual: Some(AuthMechanism::Environment),
                ..
            }) => {}
            _ => panic!("a pinned login must not become an environment key"),
        }
        let model_id = catalog
            .provider("openrouter")
            .expect("provider")
            .models()
            .into_iter()
            .next()
            .expect("a model")
            .id;
        let error = catalog
            .resolve_model_requiring(&format!("openrouter/{model_id}"), AuthMechanism::OauthLogin)
            .err()
            .expect("refused")
            .to_string();
        assert!(error.contains("nothing was sent"), "{error}");
        assert!(!error.contains("ambient-key"), "{error}");

        // Nothing configured at all is the same refusal, not a panic.
        match catalog.resolve_auth_requiring("mistral", AuthMechanism::StoredKey) {
            Err(CatalogError::AuthMechanismMismatch { actual: None, .. }) => {}
            _ => panic!("an unconfigured provider is refused"),
        }
    }

    #[test]
    fn gateway_credentials_are_classified() {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-auth-mechanism-{}-{}",
            process::id(),
            TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&directory).expect("agent dir");
        write_omni_config(&directory, &["auto"]);
        let catalog = gateway_catalog(&directory, &[]);
        assert_eq!(
            catalog
                .resolve_auth(omniroute::OMNI_PROVIDER_ID)
                .expect("resolve")
                .map(|auth| auth.mechanism()),
            Some(AuthMechanism::Gateway)
        );
        assert_eq!(
            catalog.auth_overview(omniroute::OMNI_PROVIDER_ID).active,
            Some(AuthMechanism::Gateway)
        );
        let _ = fs::remove_dir_all(&directory);
    }

    /// Nothing renews a login. One another tool stored that has run out is
    /// that provider's problem, said plainly: it does not hide the other
    /// providers, and no key in the environment takes its place.
    #[test]
    fn an_expired_stored_login_is_reported_and_leaves_other_providers_configured() {
        let store = Arc::new(CredentialStore::in_memory());
        store
            .put("radius", Credential::oauth("stale", "pi-refresh", 1))
            .expect("store expired credential");
        let catalog = catalog_with_store(
            Arc::clone(&store),
            &[
                ("OPENAI_API_KEY", "openai-key"),
                ("RADIUS_API_KEY", "radius-key"),
            ],
        );

        assert_eq!(
            catalog
                .configured_provider_ids()
                .expect("one dead login does not fail enumeration"),
            vec!["openai"]
        );
        let error = match catalog.resolve_auth("radius") {
            Err(error @ CatalogError::StoredLoginExpired { .. }) => error.to_string(),
            _ => panic!("an expired login is reported as one"),
        };
        assert_eq!(
            error,
            "the login stored for \"radius\" has expired or holds no token, and GoshCoder cannot renew it; sign in again with the tool that stored it, or run `goshcoder auth logout radius` and use an API key"
        );
        assert!(!catalog.is_configured("radius").expect("configured"));
        assert!(!catalog.has_credential("radius"));
        // The stored entry is as it was: nothing was refreshed or written.
        let kept = store.read_raw("radius").expect("read").expect("kept");
        assert_eq!((kept.access(), kept.refresh()), ("stale", "pi-refresh"));
        assert_eq!(kept.expires_at_ms(), 1);
        // The environment key is used when asked for by name, and only then.
        assert_eq!(
            catalog
                .resolve_auth_requiring("radius", AuthMechanism::Environment)
                .expect("asked for explicitly")
                .api_key(),
            Some("radius-key")
        );

        // The tool that owns the login renews it; that is used at once.
        store
            .put(
                "radius",
                Credential::oauth("renewed", "pi-refresh", i64::MAX),
            )
            .expect("store renewed credential");
        let auth = catalog
            .resolve_auth("radius")
            .expect("resolve")
            .expect("the renewed login");
        assert_eq!(auth.api_key(), Some("renewed"));
        assert_eq!(auth.mechanism(), AuthMechanism::OauthLogin);
        assert!(catalog.has_credential("radius"));

        // OpenRouter's login is a key, which no expiry applies to; one
        // without a key in it is said to be unusable, with the way back.
        store
            .put("openrouter", Credential::oauth("minted-key", "", 1))
            .expect("store");
        assert_eq!(
            catalog
                .resolve_auth("openrouter")
                .expect("resolve")
                .expect("the minted key")
                .api_key(),
            Some("minted-key")
        );
        store
            .put("openrouter", Credential::oauth("", "", i64::MAX))
            .expect("store");
        let error = catalog
            .resolve_auth("openrouter")
            .err()
            .expect("no key to use")
            .to_string();
        assert!(
            error.ends_with("run `goshcoder auth login openrouter`"),
            "{error}"
        );
    }

    // Ageing the lock opens a directory as a file, which Windows refuses.
    #[cfg(unix)]
    #[test]
    fn writers_honour_pis_directory_lock_and_release_it() {
        let directory = test_directory("pi-lock");
        fs::create_dir_all(&directory).expect("create temp directory");
        let path = directory.join("auth.json");
        let pi_lock = directory.join("auth.json.lock");
        let wait = Duration::from_millis(300);
        let store = CredentialStore::file(&path).with_lock_wait(wait);

        // An earlier GoshCoder left a regular file where pi wants its
        // directory: it is cleared, and nothing is left behind afterwards.
        fs::write(&pi_lock, b"").expect("old lock file");
        store
            .put("openai", Credential::api_key("one"))
            .expect("write despite the old lock file");
        assert!(!pi_lock.exists(), "pi's lock is released after the write");

        // pi holds its lock (a fresh directory): GoshCoder waits, then gives up.
        fs::create_dir(&pi_lock).expect("pi takes its lock");
        match store.put("openai", Credential::api_key("two")) {
            Err(CatalogError::CredentialLockTimeout { .. }) => {}
            _ => panic!("a held pi lock must be waited for"),
        }
        assert!(pi_lock.is_dir(), "a live pi lock is never taken away");

        // A pi lock whose holder stopped refreshing it is stale and reclaimed.
        File::open(&pi_lock)
            .and_then(|lock| lock.set_modified(SystemTime::now() - Duration::from_secs(120)))
            .expect("age the lock");
        store
            .put("openai", Credential::api_key("three"))
            .expect("a stale pi lock is reclaimed");
        assert!(!pi_lock.exists());
        assert_eq!(
            store
                .read_raw("openai")
                .expect("read")
                .map(|c| c.key().to_owned())
                .as_deref(),
            Some("three")
        );
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn credential_store_bounds_writer_waits_without_blocking_readers() {
        let directory = test_directory("auth-lock");
        fs::create_dir_all(&directory).expect("create temp directory");
        let path = directory.join("auth.json");
        let wait = Duration::from_millis(300);
        let store = Arc::new(CredentialStore::file(&path).with_lock_wait(wait));
        store
            .put("openai", Credential::api_key("openai-key"))
            .expect("seed credential");

        let (entered_sender, entered) = mpsc::channel();
        let (release_sender, release) = mpsc::channel::<()>();
        let holder = {
            let store = Arc::clone(&store);
            thread::spawn(move || {
                store.modify("anthropic", move |_| {
                    entered_sender.send(()).expect("signal entry");
                    release.recv().expect("wait for release");
                    Ok(Some(Credential::oauth("access", "refresh", 1)))
                })
            })
        };
        entered
            .recv_timeout(Duration::from_secs(10))
            .expect("update closure runs");

        // A reader is never queued behind a writer's token exchange.
        let (read_sender, read) = mpsc::channel();
        {
            let store = Arc::clone(&store);
            thread::spawn(move || {
                let _ = read_sender.send(store.read_raw("openai"));
            });
        }
        let read = read
            .recv_timeout(Duration::from_secs(5))
            .expect("read completes while the writer holds its locks")
            .expect("read succeeds");
        assert_eq!(
            read.map(|credential| credential.key().to_owned())
                .as_deref(),
            Some("openai-key")
        );

        // A second writer in this process fails within its bound ...
        let started = Instant::now();
        match store.put("groq", Credential::api_key("groq-key")) {
            Err(CatalogError::CredentialLockTimeout { .. }) => {}
            _ => panic!("a held writer lock must time out rather than block"),
        }
        assert!(started.elapsed() < Duration::from_secs(5));
        // ... and so does one in another process, which shares only the lock file.
        let sibling = CredentialStore::file(&path).with_lock_wait(wait);
        match sibling.put("groq", Credential::api_key("groq-key")) {
            Err(CatalogError::CredentialLockTimeout { .. }) => {}
            _ => panic!("the OS lock must be held across the update closure"),
        }

        // A foreign writer that does not share the lock lands an entry while
        // the closure runs; the eventual write must keep it.
        let mut on_disk: Map<String, Value> =
            serde_json::from_slice(&fs::read(&path).expect("read auth.json"))
                .expect("parse auth.json");
        on_disk.insert(
            "foreign".to_owned(),
            json!({"type": "api_key", "key": "foreign-key"}),
        );
        fs::write(&path, serde_json::to_vec(&on_disk).expect("serialize")).expect("foreign write");

        release_sender.send(()).expect("release the holder");
        holder
            .join()
            .expect("holder thread")
            .expect("modify succeeds");
        let listed: Vec<_> = store
            .list()
            .expect("list")
            .into_iter()
            .map(|credential| credential.provider_id)
            .collect();
        assert_eq!(listed, vec!["anthropic", "foreign", "openai"]);
        sibling
            .put("groq", Credential::api_key("groq-key"))
            .expect("lock is released after modify");
        fs::remove_dir_all(directory).expect("remove temp directory");
    }

    #[test]
    fn stored_bedrock_profile_credential_configures_ambient_auth() {
        let profiles = test_directory("stored-bedrock-profile");
        fs::create_dir_all(&profiles).expect("profile directory");
        let config_file = profiles.join("config");
        fs::write(
            &config_file,
            "[profile work]\ncredential_process = /usr/bin/false\n",
        )
        .expect("config file");
        let config_path = config_file.display().to_string();
        let store = Arc::new(CredentialStore::in_memory());
        let mut credential = Credential::api_key("");
        credential.set_environment("AWS_PROFILE", "work");
        store
            .put("amazon-bedrock", credential)
            .expect("store profile credential");
        let catalog = Catalog::with_environment_and_file_exists(
            Some(store),
            test_environment(&[("AWS_CONFIG_FILE", config_path.as_str())]),
            Arc::new(|_| false),
        )
        .expect("catalog");
        let auth = catalog
            .resolve_auth("amazon-bedrock")
            .expect("resolve")
            .expect("a stored profile configures Bedrock without a key");
        assert!(auth.is_ambient());
        assert_eq!(auth.source(), "stored credential");
        assert_eq!(
            auth.environment().get("AWS_PROFILE").map(String::as_str),
            Some("work")
        );
        assert_eq!(
            catalog.configured_provider_ids().expect("configured"),
            vec!["amazon-bedrock"]
        );
        fs::remove_dir_all(&profiles).ok();
    }

    #[test]
    fn auth_file_tolerates_bom_and_float_expiry_and_degrades_when_unreadable() {
        let directory = test_directory("auth-tolerant");
        fs::create_dir_all(&directory).expect("create temp directory");
        let path = directory.join("auth.json");
        let mut content = UTF8_BOM.to_vec();
        content.extend_from_slice(
            br#"{"anthropic":{"type":"oauth","refresh":"r","access":"a","expires":1.7e12}}"#,
        );
        fs::write(&path, content).expect("write auth.json");
        let store = CredentialStore::file(&path);
        let credential = store
            .read_raw("anthropic")
            .expect("byte-order mark is stripped")
            .expect("credential is present");
        assert_eq!(credential.expires_at_ms(), 1_700_000_000_000);

        fs::write(&path, b"{not json").expect("corrupt auth.json");
        let catalog = Catalog::with_environment_and_file_exists(
            Some(Arc::new(CredentialStore::file(&path))),
            test_environment(&[("OPENAI_API_KEY", "openai-key")]),
            Arc::new(|_| false),
        )
        .expect("catalog");
        assert_eq!(
            catalog
                .configured_provider_ids()
                .expect("an unreadable auth.json degrades to ambient credentials"),
            vec!["openai"]
        );
        assert!(
            catalog
                .credential_store_warning()
                .is_some_and(|warning| warning.contains("auth.json"))
        );
        assert!(
            store.list().is_err(),
            "explicit listing still reports the parse failure"
        );
        fs::remove_dir_all(directory).expect("remove temp directory");
    }

    #[test]
    fn unknown_credential_types_round_trip_verbatim() {
        let directory = test_directory("auth-unknown");
        fs::create_dir_all(&directory).expect("create temp directory");
        let path = directory.join("auth.json");
        let future = json!({
            "type": "future-kind",
            "refresh": "r",
            "access": "a",
            "expires": 1.5,
            "key": 7,
            "nested": {"x": true}
        });
        fs::write(
            &path,
            serde_json::to_vec(&json!({"future": future})).expect("serialize"),
        )
        .expect("write auth.json");
        let store = CredentialStore::file(&path);
        store
            .put("openai", Credential::api_key("openai-key"))
            .expect("write another provider");
        let on_disk: Value = serde_json::from_slice(&fs::read(&path).expect("read auth.json"))
            .expect("parse auth.json");
        assert_eq!(on_disk["future"], future);
        assert_eq!(
            store
                .read_raw("future")
                .expect("read")
                .expect("present")
                .kind(),
            &CredentialKind::Other("future-kind".to_owned())
        );
        fs::remove_dir_all(directory).expect("remove temp directory");
    }

    #[test]
    fn file_store_cache_observes_external_rewrites() {
        let directory = test_directory("auth-cache");
        fs::create_dir_all(&directory).expect("create temp directory");
        let path = directory.join("auth.json");
        let store = CredentialStore::file(&path);
        let key = |store: &CredentialStore| {
            store
                .read_raw("openai")
                .expect("read")
                .expect("present")
                .key()
                .to_owned()
        };
        fs::write(&path, br#"{"openai":{"type":"api_key","key":"aaaa"}}"#).expect("write");
        assert_eq!(key(&store), "aaaa");
        assert!(
            lock_unpoisoned(&store.cache).is_some(),
            "file reads are cached"
        );
        thread::sleep(Duration::from_millis(20));
        // Same length and inode: only the timestamp distinguishes this rewrite.
        fs::write(&path, br#"{"openai":{"type":"api_key","key":"bbbb"}}"#).expect("rewrite");
        assert_eq!(key(&store), "bbbb");
        fs::write(
            &path,
            br#"{"openai":{"type":"api_key","key":"longer-key"}}"#,
        )
        .expect("rewrite");
        assert_eq!(key(&store), "longer-key");
        fs::remove_file(&path).expect("remove auth.json");
        assert!(
            store
                .read_raw("openai")
                .expect("a missing file reads as empty")
                .is_none()
        );
        fs::remove_dir_all(directory).expect("remove temp directory");
    }

    fn muse_catalog(store: Arc<CredentialStore>, agent_dir: &Path) -> Catalog {
        Catalog::with_environment_and_file_exists(
            Some(store),
            test_environment(&[]),
            Arc::new(|_| false),
        )
        .expect("catalog")
        .with_dynamic_paths(DynamicPaths::for_agent_dir(agent_dir))
    }

    #[test]
    fn a_driven_agents_models_are_its_default_and_what_it_last_listed() {
        let agent_dir = test_directory("agent-models");
        let catalog = muse_catalog(Arc::new(CredentialStore::in_memory()), &agent_dir);
        let ids = |provider: &str| {
            catalog
                .provider(provider)
                .expect("the provider")
                .models()
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>()
        };
        // Nothing listed yet: what is bundled.
        assert_eq!(ids("antigravity"), ["default"]);
        let bundled = ids("muse-code");
        assert!(bundled.contains(&"default".to_owned()) && bundled.len() > 1);

        let path = config::agent_models_path_in(&agent_dir);
        let pair = |id: &str, name: &str| (id.to_owned(), name.to_owned());
        crate::agents::note_models(
            &path,
            "antigravity",
            &[
                pair("gemini-pro", "Gemini Pro"),
                pair("gemini-flash", "Gemini Flash"),
            ],
        );
        crate::agents::note_models(
            &path,
            "muse-code",
            &[
                pair("muse-spark-1.3", "Spark"),
                pair("muse-nova-9", "Muse Nova 9"),
            ],
        );
        // A provider that is not a driven agent takes nothing from the file.
        crate::agents::note_models(&path, "openai", &[pair("gpt-imaginary", "Imaginary")]);
        catalog.refresh_dynamic();

        assert_eq!(
            ids("antigravity"),
            ["default", "gemini-pro", "gemini-flash"]
        );
        let listed = catalog.model("antigravity", "gemini-pro").expect("listed");
        assert_eq!(listed.name, "Gemini Pro");
        assert_eq!(listed.api, crate::agents::API);
        assert_eq!(listed.provider, "antigravity");
        // What the agent lists replaces the bundled guesses; a model the
        // catalog knows keeps its own entry.
        assert_eq!(
            ids("muse-code"),
            ["default", "muse-spark-1.3", "muse-nova-9"]
        );
        assert_eq!(
            catalog
                .model("muse-code", "muse-spark-1.3")
                .expect("known")
                .name,
            "Muse Spark 1.3"
        );
        assert!(catalog.model("openai", "gpt-imaginary").is_none());

        // An agent knows its own models and need not list them: a name
        // given for one is passed on as it stands, the agent's to refuse.
        let named = catalog
            .model("claude-code", "opus[1m]")
            .expect("a name for the agent");
        assert_eq!(
            (named.id.as_str(), named.name.as_str()),
            ("opus[1m]", "opus[1m]")
        );
        assert_eq!(named.api, crate::agents::API);
        assert_eq!(named.provider, "claude-code");
        for refused in ["", "--dangerously-skip-permissions", "two words", "a\nb"] {
            assert!(
                catalog.model("claude-code", refused).is_none(),
                "{refused:?}"
            );
        }
        // Named alone, a model is one some provider lists: an agent would
        // otherwise claim every name there is.
        assert!(matches!(
            catalog.resolve_model("gpt-imaginary"),
            Err(CatalogError::NoConfiguredProvider { .. })
        ));
        let _ = fs::remove_dir_all(agent_dir);
    }

    /// Muse Ember 1.1 (2026-12-08) on the Meta Model API, before pi's catalog
    /// carries it, at Meta's flat rate.
    #[test]
    fn muse_ember_1_1_is_offered_on_the_meta_api() {
        let catalog = test_catalog(&[("META_API_KEY", "test-meta-key")]);
        let newer = catalog
            .model("meta", "muse-ember-1.1")
            .expect("meta/muse-ember-1.1 is in the catalog");
        let older = catalog
            .model("meta", "muse-ember-1.0")
            .expect("meta/muse-ember-1.0 is in the catalog");
        // Meta documents one set of limits and efforts for every version.
        assert_eq!(newer.name, "Muse Ember 1.1");
        assert_eq!(newer.api, older.api);
        assert_eq!(newer.base_url, older.base_url);
        assert_eq!(newer.context_window, 1_048_576);
        assert_eq!(newer.max_tokens, 524_288);
        assert_eq!(newer.input, older.input);
        assert_eq!(newer.thinking_level_map, older.thinking_level_map);
        assert_eq!(
            newer.thinking_level_map.get(llm::THINKING_MAX),
            Some(&Some(llm::THINKING_MAX.to_owned()))
        );
        assert_eq!(newer.compat, older.compat);
        assert_eq!(newer.headers, older.headers);

        // Pay-as-you-go: cheaper than 1.0, and the same rate at any length.
        assert_eq!(newer.cost.rates.input, 0.07);
        assert_eq!(newer.cost.rates.output, 0.35);
        assert_eq!(newer.cost.rates.cache_read, 0.002);
        assert!(newer.cost.tiers.is_empty(), "no long-context tier");
        assert!(!older.cost.tiers.is_empty());

        let resolved = catalog
            .resolve_model("meta/muse-ember-1.1")
            .expect("resolves with the API key");
        assert_eq!(
            resolved.auth().header("Authorization"),
            Some(Some("Bearer test-meta-key"))
        );
    }

    /// GoshCoder no longer signs in as Muse Code (`meta-muse`): a Muse Code
    /// subscription is used by running Muse Code itself (`muse-code`). A
    /// login an earlier version, or pi, left in `auth.json` is not read,
    /// not used for anything, and not removed.
    #[test]
    fn a_muse_code_login_left_in_the_credential_file_is_not_used() {
        let agent_dir = test_directory("meta-muse-left");
        let store = Arc::new(CredentialStore::in_memory());
        let mut left = Credential::oauth("muse-model-key", "identity", i64::MAX);
        left.set_extra("baseUrl", json!("https://api.meta.ai/v1"))
            .expect("extra");
        left.set_extra("subscriptionActive", json!(true))
            .expect("extra");
        store.put("meta-muse", left).expect("store");
        let catalog = muse_catalog(store.clone(), &agent_dir);

        assert!(catalog.provider("meta-muse").is_none());
        assert_eq!(
            catalog
                .resolve_model("meta-muse/muse-spark-1.3")
                .err()
                .expect("an unknown model")
                .to_string(),
            "unknown model \"meta-muse/muse-spark-1.3\". The meta-muse provider was removed in 1.2.0: GoshCoder no longer signs in to a Muse Code subscription. To use the plan, install Muse Code and run GoshCoder with `-m muse-code/default`."
        );
        // It does not sign anything else in, the Meta API least of all.
        assert!(!catalog.is_configured("meta").expect("status"));
        assert!(
            !catalog
                .configured_provider_ids()
                .expect("configured")
                .iter()
                .any(|provider| provider.contains("meta"))
        );
        // And it is still where it was, for whatever put it there.
        assert!(store.read_raw("meta-muse").expect("read").is_some());
        let _ = fs::remove_dir_all(agent_dir);
    }

    /// The `grok-cli` provider is gone: what it left in `auth.json`, and the
    /// token variable it read, sign nothing in, and the stored entry stays
    /// where it is for whatever put it there.
    #[test]
    fn a_grok_cli_login_left_in_the_credential_file_is_not_used() {
        let store = Arc::new(CredentialStore::in_memory());
        let mut left = Credential::oauth("grok-access", "grok-refresh", i64::MAX);
        left.set_extra("tokenEndpoint", json!("https://auth.x.ai/oauth2/token"))
            .expect("extra");
        store.put("grok-cli", left).expect("store");
        let catalog = catalog_with_store(store.clone(), &[("GROK_CLI_OAUTH_TOKEN", "env-token")]);

        assert!(catalog.provider("grok-cli").is_none());
        assert!(
            !catalog
                .provider_ids()
                .iter()
                .any(|provider| provider == "grok-cli")
        );
        // A session saved on one of its models names a model this version
        // does not have, which is an error to report and not a panic.
        assert!(matches!(
            catalog.resolve_model("grok-cli/grok-4.3"),
            Err(CatalogError::UnknownModel {
                removed: Some(_),
                ..
            })
        ));
        assert_eq!(
            removed_provider("grok-cli").as_deref(),
            Some(
                "The grok-cli provider was removed in 1.3.0: GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`."
            )
        );
        assert!(catalog.model("grok-cli", "grok-4.3").is_none());
        assert!(catalog.resolve_auth("grok-cli").expect("resolve").is_none());
        assert!(!catalog.has_credential("grok-cli"));
        assert_eq!(catalog.auth_overview("grok-cli"), AuthOverview::default());
        assert!(catalog.retired_login("grok-cli").is_none());
        // It does not sign xAI in either.
        assert!(!catalog.is_configured("xai").expect("status"));
        assert!(
            catalog
                .configured_provider_ids()
                .expect("configured")
                .is_empty()
        );
        assert!(store.read_raw("grok-cli").expect("read").is_some());
    }

    /// The `openai-codex` and `github-copilot` providers are gone, as
    /// `grok-cli` and `meta-muse` are: a ChatGPT or Copilot plan is used by
    /// running Codex or GitHub Copilot CLI. pi's catalog still lists their
    /// models and none of them is offered; what a login left in `auth.json`
    /// signs nothing in and stays where it is; and a reference to one of
    /// their models is an unknown model that says where the plan went.
    #[test]
    fn the_codex_and_copilot_providers_are_gone_and_say_what_replaced_them() {
        let generated = parse_raw_catalog(CATALOG_JSON, "catalog.json").expect("generated");
        let store = Arc::new(CredentialStore::in_memory());
        let mut codex = Credential::oauth("chatgpt-access", "chatgpt-refresh", i64::MAX);
        codex
            .set_extra("accountId", json!("acct-1"))
            .expect("extra");
        store.put("openai-codex", codex).expect("store");
        let mut copilot = Credential::oauth("tid=t1;exp=4000000000", "gho_token", i64::MAX);
        copilot
            .set_extra("availableModelIds", json!(["gpt-6.2-sol"]))
            .expect("extra");
        store.put("github-copilot", copilot).expect("store");
        let catalog = catalog_with_store(
            store.clone(),
            &[
                ("COPILOT_GITHUB_TOKEN", "gho_environment"),
                ("OPENAI_API_KEY", "openai-key"),
            ],
        );

        for (removed, agent, plan) in [
            ("openai-codex", "codex-cli", "a ChatGPT plan"),
            ("github-copilot", "copilot-cli", "a GitHub Copilot plan"),
        ] {
            let upstream = generated
                .get(removed)
                .unwrap_or_else(|| panic!("pi's catalog lists {removed}"));
            assert!(!upstream.is_empty(), "{removed}");
            assert!(catalog.provider(removed).is_none(), "{removed}");
            assert!(!catalog.provider_ids().iter().any(|id| id == removed));
            assert!(
                !catalog
                    .builtin_provider_ids()
                    .iter()
                    .any(|id| id == removed)
            );
            let message = format!(
                "The {removed} provider was removed in 2.0.0: GoshCoder no longer signs in to {plan}. To use the plan, install {} and run GoshCoder with `-m {agent}/default`.",
                catalog.provider(agent).expect("the agent").name
            );
            assert_eq!(removed_provider(removed), Some(message.clone()));
            for model_id in upstream.keys().map(String::as_str).chain(["no-such"]) {
                let reference = format!("{removed}/{model_id}");
                assert!(catalog.model(removed, model_id).is_none(), "{reference}");
                assert_eq!(
                    catalog
                        .resolve_model(&reference)
                        .err()
                        .unwrap_or_else(|| panic!("{reference} resolved"))
                        .to_string(),
                    format!("unknown model {reference:?}. {message}")
                );
                assert_eq!(
                    catalog
                        .resolve_model_requiring(&reference, AuthMechanism::OauthLogin)
                        .err()
                        .unwrap_or_else(|| panic!("{reference} resolved"))
                        .to_string(),
                    format!("unknown model {reference:?}. {message}")
                );
            }
            // The stored login signs nothing in, here or anywhere else.
            assert!(catalog.resolve_auth(removed).expect("resolve").is_none());
            assert!(!catalog.has_credential(removed));
            assert_eq!(catalog.auth_overview(removed), AuthOverview::default());
            assert!(catalog.retired_login(removed).is_none());
            assert!(retired_sign_in(removed).is_none());
            // And it is still where it was, for whatever put it there.
            let kept = store.read_raw(removed).expect("read").expect("kept");
            assert_eq!(*kept.kind(), CredentialKind::OAuth);
        }
        // Neither login, nor the token variable Copilot's API read, signs
        // another provider in: only the OpenAI key does, for `openai`.
        assert_eq!(
            catalog.configured_provider_ids().expect("configured"),
            ["openai"]
        );
        // The agents take their models' sizes from providers that exist.
        assert_eq!(agent_api_provider("codex-cli"), Some("openai"));
        assert_eq!(agent_api_provider("copilot-cli"), None);
        for provider in catalog.providers() {
            if let Some(api_provider) = agent_api_provider(&provider.id) {
                assert!(
                    catalog.provider(api_provider).is_some(),
                    "{} takes sizes from {api_provider}",
                    provider.id
                );
            }
        }
        // A model of any other provider, known or not, says nothing of it.
        assert!(matches!(
            catalog.resolve_model("openai/no-such-model"),
            Err(CatalogError::UnknownModel { removed: None, .. })
        ));
        assert_eq!(removed_provider("openai"), None);
        assert_eq!(removed_provider("codex-cli"), None);
        assert!(matches!(
            catalog.resolve_model_requiring("gpt-6.2-sol", AuthMechanism::Environment),
            Err(CatalogError::UnknownModel { removed: None, .. })
        ));
    }

    /// Every model the catalog bundles belongs to a provider that exists,
    /// and no provider or model speaks a protocol GoshCoder does not.
    #[test]
    fn no_bundled_model_belongs_to_a_provider_that_is_gone() {
        let data = builtin_data().expect("embedded catalog");
        for (provider_id, models) in &data.models {
            assert!(
                provider_definition(provider_id).is_some(),
                "bundled models for unknown provider {provider_id}"
            );
            assert!(RemovedProvider::of(provider_id).is_none(), "{provider_id}");
            for model in models.values() {
                assert_ne!(model.api, "openai-codex-responses", "{}", model.id);
                // No model asks for requests that name another program as
                // their sender, as the Copilot entries did (VS Code's
                // Copilot Chat).
                for name in model.headers.keys() {
                    let name = name.to_ascii_lowercase();
                    assert!(
                        name != "user-agent"
                            && !name.starts_with("editor-")
                            && !name.starts_with("copilot-"),
                        "{provider_id}/{} sends {name}",
                        model.id
                    );
                }
            }
        }
        for removed in REMOVED_PROVIDERS {
            assert!(provider_definition(removed.id).is_none(), "{}", removed.id);
            let agent = removed
                .agent_model
                .split_once('/')
                .expect("a model reference")
                .0;
            let definition = provider_definition(agent).expect("the agent that replaced it");
            assert_eq!(definition.auth_kind, AuthKind::Agent);
            assert_eq!(definition.name, removed.agent);
            assert!(
                data.models[agent].contains_key(crate::agents::DEFAULT_MODEL),
                "{agent}"
            );
        }
        // The only sign-in left is the one that mints a key the user owns.
        let with_login = PROVIDER_DEFINITIONS
            .iter()
            .filter(|definition| definition.supports_oauth)
            .map(|definition| definition.id)
            .collect::<Vec<_>>();
        assert_eq!(with_login, ["openrouter", "radius"]);
        assert_eq!(oauth::implemented_provider_ids(), ["openrouter"]);
    }

    // -- Sign-ins GoshCoder no longer performs ----------------------------------
    //
    // The rule these tests hold: a credential of a subscription sign-in
    // GoshCoder used to perform is never sent, and the credential the
    // resolution order selects is never passed over for an API key behind
    // it. A user on a plan is not moved to per-use billing unless they ask.

    const CLAUDE_PLAN: &str = "as of 1.3.0 GoshCoder no longer signs in to a Claude Pro/Max subscription. To use the plan, install Claude Code and run GoshCoder with `-m claude-code/default`. To use the Anthropic API instead, which is billed per use,";

    fn anthropic_model(catalog: &Catalog) -> String {
        let model = catalog
            .provider("anthropic")
            .expect("provider")
            .models()
            .into_iter()
            .next()
            .expect("a model");
        format!("anthropic/{}", model.id)
    }

    /// Resolution and the explanation agree: a retired credential is the one
    /// reason these providers resolve to nothing while holding something.
    fn assert_blocked(catalog: &Catalog, provider: &str) -> String {
        assert!(
            catalog.resolve_auth(provider).expect("resolve").is_none(),
            "{provider} resolved to a credential"
        );
        assert!(!catalog.is_configured(provider).expect("configured"));
        assert!(!catalog.has_credential(provider));
        assert_eq!(catalog.auth_overview(provider).active, None);
        assert!(!catalog.auth_overview(provider).environment_shadowed);
        assert!(
            !catalog
                .configured_provider_ids()
                .expect("configured")
                .iter()
                .any(|configured| configured == provider)
        );
        catalog
            .retired_login(provider)
            .unwrap_or_else(|| panic!("{provider} is blocked without an explanation"))
    }

    #[test]
    fn a_stored_claude_login_is_not_used_and_no_api_key_takes_its_place() {
        let store = Arc::new(CredentialStore::in_memory());
        store
            .put(
                "anthropic",
                Credential::oauth("sk-ant-oat01-stored-access", "stored-refresh", i64::MAX),
            )
            .expect("store");
        let catalog = catalog_with_store(
            Arc::clone(&store),
            &[("ANTHROPIC_API_KEY", "sk-ant-api03-environment")],
        );
        let definition = catalog.provider("anthropic").expect("provider");
        assert!(!definition.supports_oauth);
        assert!(oauth::OAuthProviderId::parse("anthropic").is_none());

        let retired = assert_blocked(&catalog, "anthropic");
        assert_eq!(
            retired,
            format!(
                "The Claude subscription login stored in auth.json is not used: {CLAUDE_PLAN} run `goshcoder auth logout anthropic`, then set ANTHROPIC_API_KEY or run `goshcoder auth set anthropic`."
            )
        );
        // The key in the environment is there, and listed as a secret, but
        // it is not what the provider resolves to.
        assert_eq!(
            catalog.auth_overview("anthropic").environment,
            ["ANTHROPIC_API_KEY"]
        );

        // Selecting one of its models says why, and names no secret.
        let reference = anthropic_model(&catalog);
        let error = match catalog.resolve_model(&reference) {
            Err(error @ CatalogError::RetiredLogin { .. }) => error.to_string(),
            _ => panic!("a retired login is reported as one"),
        };
        assert_eq!(
            error,
            format!("provider \"anthropic\" has no credentials GoshCoder can use. {retired}")
        );
        assert!(!error.contains("sk-ant"), "{error}");
        // So does a bare model name only that provider lists.
        let bare = reference.split_once('/').expect("qualified").1;
        if catalog
            .providers()
            .iter()
            .all(|provider| provider.id == "anthropic" || provider.model(bare).is_none())
        {
            assert!(matches!(
                catalog.resolve_model(bare),
                Err(CatalogError::RetiredLogin { .. })
            ));
        }

        // Asking for the environment key by name is a choice, and is served.
        let key = catalog
            .resolve_auth_requiring("anthropic", AuthMechanism::Environment)
            .expect("the environment key, asked for explicitly");
        assert_eq!(key.api_key(), Some("sk-ant-api03-environment"));
        assert_eq!(key.mechanism(), AuthMechanism::Environment);
        assert!(catalog.retired_environment_login("anthropic").is_none());
        // Asking for the login is refused: there is no such sign-in.
        match catalog.resolve_auth_requiring("anthropic", AuthMechanism::OauthLogin) {
            Err(CatalogError::AuthMechanismMismatch { actual: None, .. }) => {}
            _ => panic!("the stored login is not a credential"),
        }
        // A key handed over directly is the caller's own choice too.
        assert_eq!(
            catalog
                .resolve_auth_with_key("anthropic", "sk-ant-api03-direct")
                .expect("resolve")
                .map(|auth| auth.mechanism()),
            Some(AuthMechanism::Override)
        );

        // Nothing touched the stored login, which pi may still be using.
        let kept = store.read_raw("anthropic").expect("read").expect("kept");
        assert_eq!(*kept.kind(), CredentialKind::OAuth);
        assert_eq!(kept.access(), "sk-ant-oat01-stored-access");
        assert_eq!(kept.refresh(), "stored-refresh");

        // Removing it is the user's decision; the key is used from then on.
        store.delete("anthropic").expect("log out");
        let auth = catalog
            .resolve_auth("anthropic")
            .expect("resolve")
            .expect("the environment key");
        assert_eq!(auth.api_key(), Some("sk-ant-api03-environment"));
        assert_eq!(auth.mechanism(), AuthMechanism::Environment);
        assert!(catalog.retired_login("anthropic").is_none());
        assert!(catalog.has_credential("anthropic"));
    }

    #[test]
    fn a_claude_subscription_token_in_the_environment_blocks_the_keys_after_it() {
        let empty = || Arc::new(CredentialStore::in_memory());
        // The variable for a subscription token, whatever it holds.
        for token in ["sk-ant-oat01-environment", "anything-at-all"] {
            let catalog = catalog_with_store(
                empty(),
                &[
                    ("ANTHROPIC_OAUTH_TOKEN", token),
                    ("ANTHROPIC_API_KEY", "sk-ant-api03-environment"),
                ],
            );
            assert_eq!(
                assert_blocked(&catalog, "anthropic"),
                format!(
                    "The Claude subscription token in ANTHROPIC_OAUTH_TOKEN is not used: {CLAUDE_PLAN} unset ANTHROPIC_OAUTH_TOKEN, then set ANTHROPIC_API_KEY or run `goshcoder auth set anthropic`."
                )
            );
            // There is no environment key to ask for behind it either.
            let error =
                match catalog.resolve_auth_requiring("anthropic", AuthMechanism::Environment) {
                    Err(error @ CatalogError::RetiredLogin { .. }) => error.to_string(),
                    _ => panic!("the token variable is read before the key"),
                };
            assert!(error.contains("ANTHROPIC_OAUTH_TOKEN"), "{error}");
            assert!(!error.contains(token), "{error}");
            assert_eq!(
                catalog.retired_environment_login("anthropic"),
                catalog.retired_login("anthropic")
            );
            // Both variables hold secrets, used or not.
            assert_eq!(
                catalog.auth_overview("anthropic").environment,
                ["ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"]
            );
        }

        // A subscription token put where a key or bearer token goes.
        let in_key = catalog_with_store(empty(), &[("ANTHROPIC_API_KEY", "sk-ant-oat01-as-key")]);
        assert_eq!(
            assert_blocked(&in_key, "anthropic"),
            format!(
                "The Claude subscription token in ANTHROPIC_API_KEY is not used: {CLAUDE_PLAN} put an API key in ANTHROPIC_API_KEY instead, or unset it and run `goshcoder auth set anthropic`."
            )
        );
        let in_bearer = catalog_with_store(
            empty(),
            &[
                ("ANTHROPIC_AUTH_TOKEN", "sk-ant-oat01-as-bearer"),
                ("ANTHROPIC_API_KEY", "sk-ant-api03-environment"),
            ],
        );
        assert_eq!(
            assert_blocked(&in_bearer, "anthropic"),
            format!(
                "The Claude subscription token in ANTHROPIC_AUTH_TOKEN is not used: {CLAUDE_PLAN} unset ANTHROPIC_AUTH_TOKEN, then set ANTHROPIC_API_KEY or run `goshcoder auth set anthropic`."
            )
        );

        // A stored API key is read before any variable, so it is used.
        let stored = empty();
        stored
            .put("anthropic", Credential::api_key("sk-ant-api03-stored"))
            .expect("store");
        let behind_a_key = catalog_with_store(
            stored,
            &[("ANTHROPIC_OAUTH_TOKEN", "sk-ant-oat01-environment")],
        );
        let auth = behind_a_key
            .resolve_auth("anthropic")
            .expect("resolve")
            .expect("the stored key");
        assert_eq!(auth.api_key(), Some("sk-ant-api03-stored"));
        assert_eq!(auth.mechanism(), AuthMechanism::StoredKey);
        assert!(behind_a_key.retired_login("anthropic").is_none());
        // But the variable behind it is no key to move to.
        assert!(!behind_a_key.auth_overview("anthropic").environment_shadowed);
        assert!(
            behind_a_key
                .retired_environment_login("anthropic")
                .is_some()
        );
    }

    #[test]
    fn an_anthropic_api_key_works_as_it_did() {
        let empty = || Arc::new(CredentialStore::in_memory());
        let catalog = catalog_with_store(empty(), &[("ANTHROPIC_API_KEY", "sk-ant-api03-key")]);
        let auth = catalog
            .resolve_auth("anthropic")
            .expect("resolve")
            .expect("the key");
        assert_eq!(auth.api_key(), Some("sk-ant-api03-key"));
        assert_eq!(auth.source(), "ANTHROPIC_API_KEY");
        assert_eq!(auth.mechanism(), AuthMechanism::Environment);
        assert!(auth.headers().is_empty());
        assert!(auth.environment().is_empty());
        assert!(catalog.retired_login("anthropic").is_none());
        assert!(catalog.retired_environment_login("anthropic").is_none());
        assert!(catalog.has_credential("anthropic"));
        assert_eq!(
            catalog.auth_overview("anthropic").active,
            Some(AuthMechanism::Environment)
        );
        let resolved = catalog
            .resolve_model(&anthropic_model(&catalog))
            .expect("resolves");
        assert!(
            resolved.effective_headers().is_empty(),
            "an API-key request carries no header of GoshCoder's choosing"
        );

        // A bearer token for a gateway keeps its header shape and its place
        // ahead of the key.
        let bearer = catalog_with_store(
            empty(),
            &[
                ("ANTHROPIC_AUTH_TOKEN", "gateway-token"),
                ("ANTHROPIC_API_KEY", "sk-ant-api03-key"),
            ],
        );
        let auth = bearer
            .resolve_auth("anthropic")
            .expect("resolve")
            .expect("the token");
        assert_eq!(auth.api_key(), Some("gateway-token"));
        assert_eq!(auth.source(), "ANTHROPIC_AUTH_TOKEN");
        assert_eq!(
            auth.header("Authorization"),
            Some(Some("Bearer gateway-token"))
        );
        assert_eq!(auth.header("x-api-key"), Some(None));

        // A stored key, and a key given directly.
        let store = empty();
        store
            .put("anthropic", Credential::api_key("sk-ant-api03-stored"))
            .expect("store");
        let stored = catalog_with_store(store, &[("ANTHROPIC_API_KEY", "sk-ant-api03-key")]);
        let auth = stored
            .resolve_auth("anthropic")
            .expect("resolve")
            .expect("the stored key");
        assert_eq!(auth.api_key(), Some("sk-ant-api03-stored"));
        assert_eq!(auth.source(), "stored credential");
        assert!(stored.auth_overview("anthropic").environment_shadowed);
        assert!(stored.retired_login("anthropic").is_none());

        // With nothing at all there is nothing to explain.
        let nothing = catalog_with_store(empty(), &[]);
        assert!(
            nothing
                .resolve_auth("anthropic")
                .expect("resolve")
                .is_none()
        );
        assert!(nothing.retired_login("anthropic").is_none());
        assert!(matches!(
            nothing.resolve_model(&anthropic_model(&nothing)),
            Err(CatalogError::ProviderNotConfigured { .. })
        ));
    }

    #[test]
    fn a_claude_subscription_token_saved_as_a_key_is_not_used() {
        let stored_key = format!(
            "The Claude subscription token stored as a key in auth.json is not used: {CLAUDE_PLAN} run `goshcoder auth logout anthropic`, then set ANTHROPIC_API_KEY or run `goshcoder auth set anthropic`."
        );
        let environment: &[(&str, &str)] = &[
            ("ANTHROPIC_API_KEY", "sk-ant-api03-environment"),
            ("BORROWED_TOKEN", "sk-ant-oat01-from-a-variable"),
        ];
        // Written out, or named through a variable.
        for key in ["sk-ant-oat01-stored-as-key", "$BORROWED_TOKEN"] {
            let store = Arc::new(CredentialStore::in_memory());
            store
                .put("anthropic", Credential::api_key(key))
                .expect("store");
            let catalog = catalog_with_store(Arc::clone(&store), environment);
            assert_eq!(assert_blocked(&catalog, "anthropic"), stored_key, "{key}");
            // The environment key is still there to be asked for by name.
            assert_eq!(
                catalog
                    .resolve_auth_requiring("anthropic", AuthMechanism::Environment)
                    .expect("asked for explicitly")
                    .api_key(),
                Some("sk-ant-api03-environment")
            );
            assert_eq!(
                store
                    .read_raw("anthropic")
                    .expect("read")
                    .expect("kept")
                    .key(),
                key
            );
        }

        // Produced by a command: known once a request has run the command.
        {
            let _test_lock = lock_unpoisoned(&COMMAND_TEST_LOCK);
            let command = format!(
                "!echo sk-ant-oat01-from-a-command-{}",
                TEST_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            );
            let store = Arc::new(CredentialStore::in_memory());
            store
                .put("anthropic", Credential::api_key(command))
                .expect("store");
            let catalog = catalog_with_store(store, environment);
            assert!(catalog.retired_login("anthropic").is_none(), "not run yet");
            assert!(
                catalog
                    .resolve_auth("anthropic")
                    .expect("resolve")
                    .is_none()
            );
            assert_eq!(assert_blocked(&catalog, "anthropic"), stored_key);
        }

        // Handed over directly it is refused the same way.
        let plain = catalog_with_store(Arc::new(CredentialStore::in_memory()), environment);
        assert!(
            plain
                .resolve_auth_with_key("anthropic", "sk-ant-oat01-override")
                .expect("resolve")
                .is_none()
        );
    }

    #[test]
    fn a_stored_meta_login_is_not_used_and_no_api_key_takes_its_place() {
        let store = Arc::new(CredentialStore::in_memory());
        let mut login = Credential::oauth("minted-model-key", "identity-token", i64::MAX);
        login
            .set_extra("metaRefreshToken", json!("meta-refresh"))
            .expect("extra");
        store.put("meta", login).expect("store");
        let catalog = catalog_with_store(Arc::clone(&store), &[("META_API_KEY", "meta-api-key")]);
        assert!(!catalog.provider("meta").expect("provider").supports_oauth);
        assert!(oauth::OAuthProviderId::parse("meta").is_none());

        assert_eq!(
            assert_blocked(&catalog, "meta"),
            "The Meta login stored in auth.json is not used: as of 1.3.0 GoshCoder no longer signs in to a Meta account. To use a Muse Code subscription, install Muse Code and run GoshCoder with `-m muse-code/default`. To use the Meta Model API instead, which is billed per use, run `goshcoder auth logout meta`, then set META_API_KEY or run `goshcoder auth set meta`."
        );
        assert!(matches!(
            catalog.resolve_model("meta/muse-spark-1.3"),
            Err(CatalogError::RetiredLogin { .. })
        ));
        // The key is reachable by name, and only by name.
        assert_eq!(
            catalog
                .resolve_auth_requiring("meta", AuthMechanism::Environment)
                .expect("asked for explicitly")
                .header("Authorization"),
            Some(Some("Bearer meta-api-key"))
        );
        let kept = store.read_raw("meta").expect("read").expect("kept");
        assert_eq!(kept.access(), "minted-model-key");
        assert_eq!(kept.extra_string("metaRefreshToken"), Some("meta-refresh"));

        // After `goshcoder auth logout meta` the key is what is used.
        store.delete("meta").expect("log out");
        let auth = catalog
            .resolve_auth("meta")
            .expect("resolve")
            .expect("the key");
        assert_eq!(auth.source(), "META_API_KEY");
        assert_eq!(auth.mechanism(), AuthMechanism::Environment);
        assert_eq!(auth.api_key(), None);
        assert_eq!(
            auth.header("Authorization"),
            Some(Some("Bearer meta-api-key"))
        );
        assert!(catalog.retired_login("meta").is_none());
        assert!(catalog.has_credential("meta"));

        // A stored key works as it did, with or without the variable.
        store
            .put("meta", Credential::api_key("stored-meta-key"))
            .expect("store");
        let auth = catalog
            .resolve_auth("meta")
            .expect("resolve")
            .expect("the stored key");
        assert_eq!(auth.mechanism(), AuthMechanism::StoredKey);
        assert_eq!(
            auth.header("Authorization"),
            Some(Some("Bearer stored-meta-key"))
        );
        assert!(catalog.retired_login("meta").is_none());
    }

    /// xAI and Kimi For Coding take an API key, as they always did, and
    /// have no sign-in any more: GoshCoder signed in to them as the Grok CLI
    /// and the Kimi CLI. A login an earlier version left behind is not sent,
    /// not renewed, not removed, and not passed over for the key behind it.
    #[test]
    fn stored_grok_and_kimi_logins_are_not_used_and_no_api_key_takes_their_place() {
        for (provider, variable, expected) in [
            (
                "xai",
                "XAI_API_KEY",
                "The Grok subscription login stored in auth.json is not used: as of 2.0.0 GoshCoder no longer signs in to a Grok subscription. To use the plan, install Grok Build and run GoshCoder with `-m grok-build/default`. To use the xAI API instead, which is billed per use, run `goshcoder auth logout xai`, then set XAI_API_KEY or run `goshcoder auth set xai`.",
            ),
            (
                "kimi-coding",
                "KIMI_API_KEY",
                "The Kimi Code login stored in auth.json is not used: as of 2.0.0 GoshCoder no longer signs in to a Kimi Code plan. To use the plan, install Kimi Code CLI and run GoshCoder with `-m kimi-cli/default`. To use a Kimi Code API key instead, run `goshcoder auth logout kimi-coding`, then set KIMI_API_KEY or run `goshcoder auth set kimi-coding`.",
            ),
        ] {
            let store = Arc::new(CredentialStore::in_memory());
            // Expired long ago: nothing looks at the expiry, or renews it.
            let mut login = Credential::oauth("stored-access", "stored-refresh", 1);
            login
                .set_extra("idToken", json!("id-token"))
                .expect("extra");
            store.put(provider, login).expect("store");
            let catalog = catalog_with_store(Arc::clone(&store), &[(variable, "environment-key")]);
            let definition = catalog.provider(provider).expect("provider");
            assert!(!definition.supports_oauth, "{provider}");
            assert_eq!(definition.auth_kind, AuthKind::EnvKey);
            assert_eq!(definition.env_keys, [variable]);
            assert!(oauth::OAuthProviderId::parse(provider).is_none());

            assert_eq!(assert_blocked(&catalog, provider), expected);
            assert_eq!(catalog.auth_overview(provider).environment, [variable]);
            // Selecting one of its models says why, and names no secret.
            let model = catalog
                .provider(provider)
                .expect("provider")
                .models()
                .into_iter()
                .next()
                .expect("a model");
            let reference = format!("{provider}/{}", model.id);
            let error = match catalog.resolve_model(&reference) {
                Err(error @ CatalogError::RetiredLogin { .. }) => error.to_string(),
                _ => panic!("a retired login is reported as one"),
            };
            assert_eq!(
                error,
                format!("provider {provider:?} has no credentials GoshCoder can use. {expected}")
            );
            assert!(!error.contains("stored-access") && !error.contains("environment-key"));

            // The key is reachable by name, and only by name.
            let key = catalog
                .resolve_auth_requiring(provider, AuthMechanism::Environment)
                .expect("asked for explicitly");
            assert_eq!(key.api_key(), Some("environment-key"));
            assert!(catalog.retired_environment_login(provider).is_none());
            // Asking for the login is refused: there is no such sign-in.
            match catalog.resolve_auth_requiring(provider, AuthMechanism::OauthLogin) {
                Err(CatalogError::AuthMechanismMismatch { actual: None, .. }) => {}
                _ => panic!("the stored login is not a credential"),
            }
            match catalog.resolve_model_requiring(&reference, AuthMechanism::OauthLogin) {
                Err(CatalogError::AuthMechanismMismatch { actual: None, .. }) => {}
                _ => panic!("the stored login is not a credential"),
            }

            // Nothing touched the stored login, which pi may still be using.
            let kept = store.read_raw(provider).expect("read").expect("kept");
            assert_eq!(*kept.kind(), CredentialKind::OAuth);
            assert_eq!(kept.access(), "stored-access");
            assert_eq!(kept.refresh(), "stored-refresh");
            assert_eq!(kept.expires_at_ms(), 1);
            assert_eq!(kept.extra_string("idToken"), Some("id-token"));

            // After `goshcoder auth logout` the key is what is used, exactly
            // as for someone who never signed in.
            store.delete(provider).expect("log out");
            let auth = catalog
                .resolve_auth(provider)
                .expect("resolve")
                .expect("the key");
            assert_eq!(auth.source(), variable);
            assert_eq!(auth.mechanism(), AuthMechanism::Environment);
            assert_eq!(auth.api_key(), Some("environment-key"));
            assert!(auth.headers().is_empty());
            assert!(catalog.retired_login(provider).is_none());
            assert!(catalog.has_credential(provider));

            // A stored key works as it did, ahead of the variable.
            store
                .put(provider, Credential::api_key("stored-key"))
                .expect("store");
            let auth = catalog
                .resolve_auth(provider)
                .expect("resolve")
                .expect("the stored key");
            assert_eq!(auth.mechanism(), AuthMechanism::StoredKey);
            assert_eq!(auth.api_key(), Some("stored-key"));
            assert!(catalog.retired_login(provider).is_none());
            assert!(catalog.auth_overview(provider).environment_shadowed);
        }

        // With no key anywhere the login is still the reason, and the
        // explanation is the same.
        let store = Arc::new(CredentialStore::in_memory());
        store
            .put(
                "xai",
                Credential::oauth("stored-access", "stored-refresh", 1),
            )
            .expect("store");
        let alone = catalog_with_store(store, &[]);
        assert!(assert_blocked(&alone, "xai").starts_with("The Grok subscription login stored"));
        // Without a stored login there is nothing to explain.
        let plain = test_catalog(&[("XAI_API_KEY", "environment-key")]);
        assert!(plain.retired_login("xai").is_none());
        assert_eq!(
            plain
                .resolve_auth("xai")
                .expect("resolve")
                .map(|auth| auth.mechanism()),
            Some(AuthMechanism::Environment)
        );
    }

    /// Through an Aperture gateway a provider needs no key of the user's.
    /// A login stored for a provider GoshCoder has no sign-in for still
    /// owns it: the gateway's account does not quietly take over.
    #[test]
    fn a_stored_login_without_a_sign_in_is_not_replaced_by_the_gateway() {
        let agent_dir = test_directory("aperture-retired");
        fs::create_dir_all(&agent_dir).expect("agent dir");
        let mut configuration = aperture_gateway_config();
        configuration.proxy = Some(aperture::ProxyConfig {
            enabled: Some(true),
            upstream_providers: Some(
                ["anthropic", "openai", "openrouter", "xai"]
                    .into_iter()
                    .map(|id| aperture::ProxiedProviderConfig {
                        id: id.to_owned(),
                        ..aperture::ProxiedProviderConfig::default()
                    })
                    .collect(),
            ),
        });
        aperture::save_config(config::aperture_path_in(&agent_dir), &configuration)
            .expect("write aperture.json");
        let store = Arc::new(CredentialStore::in_memory());
        let catalog = catalog_with_store(
            Arc::clone(&store),
            &[("ANTHROPIC_API_KEY", "sk-ant-api03-environment")],
        )
        .with_dynamic_paths(DynamicPaths::for_agent_dir(&agent_dir));
        let source = |provider: &str| {
            catalog
                .resolve_auth(provider)
                .expect("resolve")
                .map(|auth| (auth.mechanism(), auth.api_key().map(str::to_owned)))
        };
        let gateway = Some((
            AuthMechanism::Gateway,
            Some(APERTURE_PLACEHOLDER_KEY.to_owned()),
        ));

        // Nothing stored: the gateway supplies the credential.
        assert_eq!(source("anthropic"), gateway);
        assert!(catalog.retired_login("anthropic").is_none());

        for provider in ["anthropic", "openai", "xai"] {
            store
                .put(
                    provider,
                    Credential::oauth("stored-access", "stored-refresh", i64::MAX),
                )
                .expect("store");
            assert_eq!(source(provider), None, "{provider}");
            assert_eq!(catalog.auth_overview(provider).active, None, "{provider}");
            assert!(!catalog.has_credential(provider), "{provider}");
        }
        assert!(
            catalog
                .retired_login("anthropic")
                .is_some_and(|retired| retired.starts_with("The Claude subscription login stored"))
        );
        assert!(
            catalog
                .retired_login("xai")
                .is_some_and(|retired| retired.starts_with("The Grok subscription login stored"))
        );
        // Asked to look past the stored entry, it is the gateway again.
        assert_eq!(
            catalog
                .resolve_auth_with_optional_key("anthropic", None, true)
                .expect("resolve")
                .map(|auth| auth.mechanism()),
            Some(AuthMechanism::Gateway)
        );

        // A provider that has a sign-in keeps sending its login through.
        assert_eq!(source("openrouter"), gateway);
        store
            .put("openrouter", Credential::oauth("minted-key", "", i64::MAX))
            .expect("store");
        assert_eq!(
            source("openrouter"),
            Some((AuthMechanism::OauthLogin, Some("minted-key".to_owned())))
        );
        // And a stored API key was never read here: the gateway stands.
        store
            .put("anthropic", Credential::api_key("sk-ant-api03-stored"))
            .expect("store");
        assert_eq!(source("anthropic"), gateway);
        fs::remove_dir_all(&agent_dir).ok();
    }

    /// CONTINUE.md promises these two checks: an extra model pi has since
    /// shipped must be deleted rather than silently shadowed, and an
    /// override must still correct something.
    #[test]
    fn extras_and_overrides_never_restate_the_generated_catalog() {
        let generated = parse_raw_catalog(CATALOG_JSON, "catalog.json").expect("generated");
        let extras = parse_raw_catalog(CATALOG_EXTRA_JSON, "catalog_extra.json").expect("extras");
        for (provider_id, models) in &extras {
            for model_id in models.keys() {
                assert!(
                    generated
                        .get(provider_id)
                        .is_none_or(|generated| !generated.contains_key(model_id)),
                    "catalog_extra.json duplicates generated model {provider_id}/{model_id}; delete the extra"
                );
            }
        }
        let overrides =
            parse_raw_catalog(CATALOG_OVERRIDES_JSON, "catalog_overrides.json").expect("overrides");
        for (provider_id, models) in &overrides {
            for (model_id, patch) in models {
                let model = &generated[provider_id][model_id];
                for (field, value) in patch {
                    assert_ne!(
                        model.get(field),
                        Some(value),
                        "catalog_overrides.json restates {provider_id}/{model_id}.{field}"
                    );
                }
            }
        }
    }

    /// pi reaches SSO, assume-role and web-identity credentials through the
    /// AWS SDK; GoshCoder cannot sign with them, so they do not make Bedrock
    /// look configured. Keys, credential_process and container credentials do.
    #[test]
    fn bedrock_is_configured_only_by_credentials_goshcoder_can_use() {
        let profiles = test_directory("bedrock-detection");
        fs::create_dir_all(&profiles).expect("profile directory");
        let config_file = profiles.join("config");
        fs::write(
            &config_file,
            "[profile sso]\nsso_session = corp\nsso_account_id = 1\n[profile role]\nrole_arn = arn:aws:iam::1:role/x\nsource_profile = sso\n",
        )
        .expect("config file");
        let config_path = config_file.display().to_string();
        let configured = |values: &[(&str, &str)]| {
            test_catalog(values)
                .resolve_auth("amazon-bedrock")
                .expect("resolve")
                .is_some()
        };
        assert!(!configured(&[
            ("AWS_PROFILE", "sso"),
            ("AWS_CONFIG_FILE", config_path.as_str()),
        ]));
        assert!(!configured(&[
            ("AWS_PROFILE", "role"),
            ("AWS_CONFIG_FILE", config_path.as_str()),
        ]));
        assert!(!configured(&[(
            "AWS_WEB_IDENTITY_TOKEN_FILE",
            "/var/run/token"
        )]));
        assert!(configured(&[(
            "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
            "/v2/credentials/abc"
        )]));
        assert!(configured(&[("AWS_BEARER_TOKEN_BEDROCK", "bedrock-token")]));
        assert!(configured(&[
            ("AWS_ACCESS_KEY_ID", "AKID"),
            ("AWS_SECRET_ACCESS_KEY", "secret"),
        ]));
        fs::remove_dir_all(&profiles).ok();
    }

    #[test]
    fn qwen_token_plan_keys_prefer_the_per_plan_variable() {
        for (provider, specific, shared) in [
            (
                "qwen-token-plan",
                "QWEN_TOKEN_PLAN_TEAM_API_KEY",
                "QWEN_TOKEN_PLAN_API_KEY",
            ),
            (
                "qwen-token-plan-cn",
                "QWEN_TOKEN_PLAN_TEAM_CN_API_KEY",
                "QWEN_TOKEN_PLAN_CN_API_KEY",
            ),
            (
                "qwen-token-plan-individual",
                "QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY",
                "QWEN_TOKEN_PLAN_API_KEY",
            ),
            (
                "qwen-token-plan-individual-cn",
                "QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY",
                "QWEN_TOKEN_PLAN_CN_API_KEY",
            ),
        ] {
            let both = test_catalog(&[(specific, "plan-key"), (shared, "shared-key")]);
            let auth = both
                .resolve_auth(provider)
                .expect("resolve")
                .expect("configured");
            assert_eq!(auth.api_key(), Some("plan-key"), "{provider}");
            let shared_only = test_catalog(&[(shared, "shared-key")]);
            let auth = shared_only
                .resolve_auth(provider)
                .expect("resolve")
                .expect("configured");
            assert_eq!(auth.api_key(), Some("shared-key"), "{provider}");
        }
        let catalog = test_catalog(&[]);
        assert!(
            catalog
                .model("qwen-token-plan-individual-cn", "qwen3.8-max")
                .is_some()
        );
    }
}
