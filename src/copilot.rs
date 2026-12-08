//! GitHub Copilot, signed in with a Copilot subscription.
//!
//! A port of pi's `auth/oauth/github-copilot.ts` (the device-code login, the
//! Copilot token exchange and the account's model list) and
//! `api/github-copilot-headers.ts` (the headers each request carries). The
//! login flow itself lives in `oauth.rs` beside the other device flows; this
//! module holds the pieces both the login and the request path read.
//!
//! The stored credential keeps pi's `auth.json` shape: `access` is the
//! short-lived Copilot token, `refresh` the GitHub OAuth token that mints a
//! new one, plus `enterpriseUrl`, `availableModelIds` and
//! `availableClassifierModelIds`.

use std::collections::BTreeSet;

use serde_json::Value;
use url::Url;

use crate::{catalog::Credential, llm};

pub const PROVIDER_ID: &str = "github-copilot";

/// pi's client id (base64-encoded in its source): the GitHub OAuth app VS
/// Code's Copilot Chat signs in with, which Copilot's token exchange accepts.
pub const CLIENT_ID: &str = "Iv1.b507a08c87ecfe98";
pub const SCOPE: &str = "read:user";
pub const USER_AGENT: &str = "GitHubCopilotChat/0.35.0";
/// pi's `COPILOT_HEADERS`; the catalog's Copilot models carry the same set.
pub const HEADERS: [(&str, &str); 4] = [
    ("User-Agent", USER_AGENT),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
];
/// Sent with the `/models` request, as pi does.
pub const API_VERSION: &str = "2026-06-01";
pub const DEFAULT_BASE_URL: &str = "https://api.individual.githubcopilot.com";

pub const ENTERPRISE_EXTRA: &str = "enterpriseUrl";
pub const AVAILABLE_MODELS_EXTRA: &str = "availableModelIds";
pub const CLASSIFIER_MODELS_EXTRA: &str = "availableClassifierModelIds";

/// A GitHub Enterprise URL or bare domain reduced to its host name, as pi's
/// `normalizeDomain`: `https://company.ghe.com/` and `company.ghe.com` both
/// give `company.ghe.com`. `None` for blank or unparsable input.
pub fn normalize_domain(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    Url::parse(&candidate)
        .ok()?
        .host_str()
        .filter(|host| !host.is_empty())
        .map(str::to_owned)
}

/// The account's API host, from the Copilot token's `proxy-ep` field:
/// `proxy.individual.githubcopilot.com` serves its API at
/// `https://api.individual.githubcopilot.com` (Business and Enterprise plans
/// get their own hosts the same way). Only a plain host name is accepted, so
/// a malformed token can never smuggle in a path or credentials.
fn base_url_from_token(token: &str) -> Option<String> {
    let proxy = token
        .split(';')
        .find_map(|field| field.trim().strip_prefix("proxy-ep="))?
        .trim();
    let host = proxy
        .strip_prefix("proxy.")
        .map_or_else(|| proxy.to_owned(), |rest| format!("api.{rest}"));
    let plain = !host.is_empty()
        && !host.starts_with('.')
        && host
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '.' | '-'));
    plain.then(|| format!("https://{host}"))
}

/// pi's `getGitHubCopilotBaseUrl`: the token's own endpoint, else the
/// Enterprise domain's Copilot API, else the individual plan's.
pub fn base_url(token: &str, enterprise_domain: Option<&str>) -> String {
    if let Some(url) = base_url_from_token(token) {
        return url;
    }
    match enterprise_domain {
        Some(domain) if !domain.is_empty() => format!("https://copilot-api.{domain}"),
        _ => DEFAULT_BASE_URL.to_owned(),
    }
}

/// The GitHub Enterprise domain a credential signed in against, if any.
pub fn enterprise_domain(credential: &Credential) -> Option<String> {
    credential
        .extra_string(ENTERPRISE_EXTRA)
        .and_then(normalize_domain)
}

/// The chat models the login recorded from the account's `/models` list, or
/// `None` when the credential has no such list (a pasted token, or a login
/// from before the list was recorded): pi's `accountModelIds`.
pub fn available_model_ids(credential: &Credential) -> Option<BTreeSet<String>> {
    credential
        .extra(AVAILABLE_MODELS_EXTRA)?
        .as_array()?
        .iter()
        .map(|id| id.as_str().map(str::to_owned))
        .collect()
}

/// The headers that depend on the conversation (pi's
/// `buildCopilotDynamicHeaders`): whether the user or the agent started this
/// request, the intent, and Copilot's flag for requests carrying images.
pub fn dynamic_headers(context: &llm::Context) -> Vec<(String, String)> {
    let initiator = match context.messages.last() {
        None | Some(llm::Message::User(_)) => "user",
        Some(_) => "agent",
    };
    let mut headers = vec![
        ("X-Initiator".to_owned(), initiator.to_owned()),
        ("Openai-Intent".to_owned(), "conversation-edits".to_owned()),
    ];
    if has_vision_input(context) {
        headers.push(("Copilot-Vision-Request".to_owned(), "true".to_owned()));
    }
    headers
}

fn has_vision_input(context: &llm::Context) -> bool {
    let has_image = |blocks: &[llm::ContentBlock]| {
        blocks
            .iter()
            .any(|block| matches!(block, llm::ContentBlock::Image(_)))
    };
    context.messages.iter().any(|message| match message {
        llm::Message::User(user) => match &user.content {
            llm::UserContent::Blocks(blocks) => has_image(blocks),
            llm::UserContent::Text(_) => false,
        },
        llm::Message::ToolResult(result) => has_image(&result.content),
        llm::Message::Assistant(_) => false,
    })
}

/// What an account's `/models` list allows, as pi's
/// `parseGitHubCopilotModelCatalog` reads it.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AccountModels {
    /// Chat models the account can pick.
    pub available: Vec<String>,
    /// Decision (classifier) models the account can call.
    pub classifiers: Vec<String>,
    /// Known models whose policy the user has not set yet; the login enables
    /// them, as Copilot's own clients do on first use.
    pub needs_policy: Vec<String>,
}

/// Parses a `/models` response. `allow_policy_fallback` is pi's workaround
/// for individual accounts that report every picker flag false despite
/// enabled policies; `known` limits automatic policy enablement to models the
/// catalog knows. `None` when the response is not a model list.
pub fn parse_account_models(
    raw: &Value,
    allow_policy_fallback: bool,
    known: &BTreeSet<String>,
) -> Option<AccountModels> {
    struct Entry<'a> {
        id: &'a str,
        kind: Option<&'a str>,
        picker_enabled: bool,
        policy: Option<&'a str>,
    }
    let entries = raw
        .get("data")?
        .as_array()?
        .iter()
        .filter_map(|item| {
            let id = item.get("id")?.as_str()?;
            let capabilities = item.get("capabilities");
            let supports_tools = capabilities
                .and_then(|capabilities| capabilities.get("supports"))
                .and_then(|supports| supports.get("tool_calls"));
            if supports_tools == Some(&Value::Bool(false)) {
                return None;
            }
            Some(Entry {
                id,
                kind: capabilities
                    .and_then(|capabilities| capabilities.get("type"))
                    .and_then(Value::as_str),
                picker_enabled: item.get("model_picker_enabled") == Some(&Value::Bool(true)),
                policy: item
                    .get("policy")
                    .and_then(|policy| policy.get("state"))
                    .and_then(Value::as_str),
            })
        })
        .collect::<Vec<_>>();
    let ids = |keep: &dyn Fn(&Entry) -> bool| {
        entries
            .iter()
            .filter(|entry| keep(entry))
            .map(|entry| entry.id.to_owned())
            .collect::<Vec<_>>()
    };
    // Decision models are never picker-enabled; the catalog lists only
    // those the account can call.
    let classifiers =
        ids(&|entry| entry.kind == Some("decisions") && entry.policy != Some("disabled"));
    let picker = ids(&|entry| entry.picker_enabled && entry.policy != Some("disabled"));
    let use_policy_fallback = allow_policy_fallback && picker.is_empty();
    let available = if !picker.is_empty() || !allow_policy_fallback {
        picker
    } else {
        ids(&|entry| entry.policy == Some("enabled"))
    };
    let needs_policy = ids(&|entry| {
        entry.policy == Some("unconfigured")
            && known.contains(entry.id)
            && (entry.picker_enabled || use_policy_fallback)
    });
    Some(AccountModels {
        available,
        classifiers,
        needs_policy,
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_api_host_comes_from_the_tokens_proxy_endpoint() {
        let token = "tid=abc;exp=1999999999;sku=copilot_pro;proxy-ep=proxy.individual.githubcopilot.com;st=dotcom";
        assert_eq!(
            base_url(token, None),
            "https://api.individual.githubcopilot.com"
        );
        assert_eq!(
            base_url("tid=1;proxy-ep=proxy.business.githubcopilot.com", None),
            "https://api.business.githubcopilot.com"
        );
        // No endpoint in the token: the Enterprise domain's API, else the
        // individual plan's.
        assert_eq!(
            base_url("tid=1;exp=2", Some("company.ghe.com")),
            "https://copilot-api.company.ghe.com"
        );
        assert_eq!(base_url("opaque", None), DEFAULT_BASE_URL);
        // A host with a path, credentials or a scheme is not a host.
        for hostile in [
            "proxy-ep=proxy.evil.example/steal",
            "proxy-ep=user@proxy.example",
            "proxy-ep=https://proxy.example",
            "proxy-ep=",
        ] {
            assert_eq!(base_url(hostile, None), DEFAULT_BASE_URL, "{hostile}");
        }
    }

    #[test]
    fn enterprise_domains_are_reduced_to_their_host() {
        assert_eq!(
            normalize_domain(" https://company.ghe.com/ ").as_deref(),
            Some("company.ghe.com")
        );
        assert_eq!(
            normalize_domain("company.ghe.com").as_deref(),
            Some("company.ghe.com")
        );
        assert_eq!(normalize_domain("   "), None);
        assert_eq!(normalize_domain("https://"), None);
    }

    #[test]
    fn the_initiator_and_vision_headers_follow_the_conversation() {
        let user = llm::Message::User(llm::UserMessage::text("hi", 1));
        let mut context = llm::Context {
            messages: vec![user],
            ..llm::Context::default()
        };
        assert_eq!(
            dynamic_headers(&context),
            vec![
                ("X-Initiator".to_owned(), "user".to_owned()),
                ("Openai-Intent".to_owned(), "conversation-edits".to_owned()),
            ]
        );
        context
            .messages
            .push(llm::Message::ToolResult(Box::new(llm::ToolResultMessage {
                role: "toolResult".to_owned(),
                tool_call_id: "call_1".to_owned(),
                tool_name: "read".to_owned(),
                content: vec![llm::ContentBlock::Image(llm::ImageContent {
                    data: "AAAA".to_owned(),
                    mime_type: "image/png".to_owned(),
                })],
                timestamp: 2,
                ..llm::ToolResultMessage::default()
            })));
        let headers = dynamic_headers(&context);
        assert!(headers.contains(&("X-Initiator".to_owned(), "agent".to_owned())));
        assert!(headers.contains(&("Copilot-Vision-Request".to_owned(), "true".to_owned())));
    }

    #[test]
    fn the_account_model_list_follows_pis_picker_and_policy_rules() {
        let known = ["claude-sonnet-5", "gpt-6-sol", "grok-4.7"]
            .into_iter()
            .map(str::to_owned)
            .collect::<BTreeSet<_>>();
        let raw = json!({"data": [
            {"id": "claude-sonnet-5", "model_picker_enabled": true, "policy": {"state": "enabled"}},
            {"id": "gpt-6-sol", "model_picker_enabled": true, "policy": {"state": "unconfigured"}},
            {"id": "grok-4.7", "model_picker_enabled": true, "policy": {"state": "disabled"}},
            {"id": "text-embedding-3", "model_picker_enabled": false,
             "capabilities": {"supports": {"tool_calls": false}}},
            {"id": "decider", "capabilities": {"type": "decisions"}, "policy": {"state": "enabled"}},
            {"id": "no-picker", "model_picker_enabled": false, "policy": {"state": "enabled"}},
            {"name": "no id"}
        ]});
        let models = parse_account_models(&raw, true, &known).expect("model list");
        assert_eq!(models.available, ["claude-sonnet-5", "gpt-6-sol"]);
        assert_eq!(models.classifiers, ["decider"]);
        assert_eq!(models.needs_policy, ["gpt-6-sol"]);

        // An individual account whose picker flags are all false falls back
        // to its enabled policies; other plans keep strict picker semantics.
        let unflagged = json!({"data": [
            {"id": "claude-sonnet-5", "policy": {"state": "enabled"}},
            {"id": "gpt-6-sol", "policy": {"state": "unconfigured"}}
        ]});
        let fallback = parse_account_models(&unflagged, true, &known).expect("model list");
        assert_eq!(fallback.available, ["claude-sonnet-5"]);
        assert_eq!(fallback.needs_policy, ["gpt-6-sol"]);
        let strict = parse_account_models(&unflagged, false, &known).expect("model list");
        assert!(strict.available.is_empty());
        assert!(strict.needs_policy.is_empty());

        assert_eq!(
            parse_account_models(&json!({"models": []}), true, &known),
            None
        );
    }
}
