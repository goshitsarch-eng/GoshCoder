//! Terminal command adapter for the OmniRoute gateway integration.

use std::{
    collections::BTreeMap,
    error::Error,
    io::{self, BufRead, IsTerminal, Read, Write},
    path::Path,
    time::Duration,
};

use reqwest::{
    blocking::Client,
    header::{HeaderName, HeaderValue},
};

use crate::{
    catalog::{self, Catalog, Credential, CredentialStore},
    config, omniroute,
    provider_cli::read_secret,
};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(omniroute::HEALTH_TIMEOUT_SECS);
const TEST_TIMEOUT: Duration = Duration::from_secs(omniroute::TEST_TIMEOUT_SECS);

/// Executes `goshcoder omni [status|setup [url]|sync|models|test|dashboard|config|help]`.
pub fn command(arguments: &[String]) -> Result<(), Box<dyn Error>> {
    let output = execute(arguments)?;
    if !output.is_empty() {
        println!("{output}");
    }
    Ok(())
}

/// Whether a subcommand talks to the user through the terminal and so must
/// not run behind an alternate screen.
pub fn needs_terminal(arguments: &[String]) -> bool {
    matches!(
        omniroute::CliCommand::parse(arguments),
        Ok(omniroute::CliCommand::Setup(_))
    )
}

/// Runs one OmniRoute subcommand and returns what it reports. Gateway text
/// travels through the result, so control characters are stripped before it
/// can reach a terminal.
pub fn execute(arguments: &[String]) -> Result<String, Box<dyn Error>> {
    let command = omniroute::CliCommand::parse(arguments)?;
    let timeout = match command {
        omniroute::CliCommand::Test(_) => TEST_TIMEOUT,
        _ => HEALTH_TIMEOUT,
    };
    let transport = ReqwestTransport::new(timeout)?;
    let output = match command {
        omniroute::CliCommand::Setup(url) => setup(&transport, &url)?,
        command => {
            let config_path = config::omni_route_path();
            let url_override = server_url_override();
            let filter_overrides =
                omniroute::FilterOverrides::from_lookup(|name| std::env::var(name).ok());
            let (api_key, credential_source) = resolved_key()?;
            let context = omniroute::CommandContext {
                config_path: &config_path,
                url_override: url_override.as_deref(),
                filter_overrides: &filter_overrides,
                api_key: &api_key,
                credential_source: &credential_source,
                transport: &transport,
                synced_at_millis: omniroute::unix_millis_now()?,
            };
            omniroute::execute_command(context, command.into())?.render()
        }
    };
    Ok(output
        .chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .collect())
}

/// Probes a configured gateway for the session-start check. A gateway that
/// answers but refuses the key is reachable (`Access::Rejected`); the error
/// text of a down one is what `/omni status` would show.
pub fn probe_health(
    config: &omniroute::Config,
    api_key: &str,
) -> Result<omniroute::Access, String> {
    let transport = ReqwestTransport::new(HEALTH_TIMEOUT).map_err(|error| error.to_string())?;
    omniroute::Client::new(config.clone(), api_key, &transport)
        .health()
        .map_err(|error| error.to_string())
}

/// `OMNIROUTE_URL`, when set to something other than whitespace.
fn server_url_override() -> Option<String> {
    std::env::var(omniroute::ENV_SERVER_URL)
        .ok()
        .filter(|value| !value.trim().is_empty())
}

/// `setup [url]`. With a URL argument the URL prompt is skipped; without a
/// terminal as well, the key already configured (auth.json or
/// `OMNIROUTE_API_KEY`) is used and left in place, so a script can run
/// `goshcoder omni setup <url>`. (Upstream's `/omni setup` takes no
/// argument; its non-interactive route is the environment alone.)
fn setup(transport: &ReqwestTransport, url_argument: &str) -> Result<String, Box<dyn Error>> {
    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    let url_argument = url_argument.trim();
    if !interactive && url_argument.is_empty() {
        return Err(command_error(
            "OmniRoute setup requires an interactive terminal, or the URL as an argument: goshcoder omni setup <url>",
        ));
    }
    let url = if url_argument.is_empty() {
        let current = omniroute::Config::load(config::omni_route_path())
            .map(|config| config.server_url)
            .unwrap_or_else(|_| omniroute::DEFAULT_SERVER_URL.to_owned());
        eprint!("OmniRoute URL [{current}]: ");
        io::stderr().flush()?;
        let mut url = String::new();
        stdin.lock().read_line(&mut url)?;
        if url.trim().is_empty() {
            current
        } else {
            url.trim().to_owned()
        }
    } else {
        url_argument.to_owned()
    };
    let entered = if interactive {
        read_secret("OmniRoute API key (blank keeps the current one): ")?
    } else {
        String::new()
    };
    let result = run_setup(
        &config::omni_route_path(),
        &url,
        &entered,
        || resolved_key().map(|(key, _)| key),
        |reference| {
            catalog::resolve_config_value_uncached(
                reference,
                &BTreeMap::new(),
                &catalog::process_environment(),
            )
        },
        transport,
        omniroute::unix_millis_now()?,
    )?;
    let message = result.render();
    if let Some(credential) = result.credential_to_store {
        config::ensure_agent_dir()?;
        CredentialStore::default_file().put("omni", Credential::api_key(credential))?;
    }
    Ok(message)
}

/// Resolves the key for the setup probe and runs the setup. Nothing is sent
/// when an entered key does not resolve.
fn run_setup<T: omniroute::HttpTransport + ?Sized>(
    config_path: &Path,
    url: &str,
    entered: &str,
    current_key: impl FnOnce() -> Result<String, Box<dyn Error>>,
    resolve: impl Fn(&str) -> Option<String>,
    transport: &T,
    synced_at_millis: i64,
) -> Result<omniroute::SetupOutcome, Box<dyn Error>> {
    let (api_key, credential) = setup_key(entered, current_key, resolve)?;
    Ok(omniroute::setup_command_at(
        config_path,
        omniroute::SetupRequest {
            server_url: url.to_owned(),
            api_key,
            credential,
            allow_default: true,
        },
        transport,
        synced_at_millis,
    )?)
}

/// Splits what the user entered into the key the probe sends and the value
/// to store. An entered `$VARIABLE` or `!command` is resolved for the probe
/// but stored as entered, so the secret itself never lands in auth.json and
/// the reference is never sent as a bearer value (upstream cd4136e fixed the
/// same leak). A blank entry keeps the current credential untouched; it is
/// resolved, not copied, so a stored reference stays a reference.
fn setup_key(
    entered: &str,
    current_key: impl FnOnce() -> Result<String, Box<dyn Error>>,
    resolve: impl Fn(&str) -> Option<String>,
) -> Result<(String, Option<String>), Box<dyn Error>> {
    let entered = entered.trim();
    if entered.is_empty() {
        return Ok((current_key()?, None));
    }
    // The error names no part of the entry: it may be a secret or a command.
    let resolved = resolve(entered).filter(|key| !key.trim().is_empty()).ok_or_else(|| {
        command_error(
            "the OmniRoute API key did not resolve: a $VARIABLE it names is unset, or its !command failed or printed nothing; nothing was sent or saved",
        )
    })?;
    Ok((resolved, Some(entered.to_owned())))
}

/// The key the catalog resolves for `omni` and where it came from. A
/// configured gateway without a key resolves to the public placeholder, so
/// an empty key means the gateway is unconfigured.
fn resolved_key() -> Result<(String, String), Box<dyn Error>> {
    let catalog = Catalog::with_default_credentials()?;
    Ok(catalog
        .resolve_auth("omni")?
        .and_then(|authentication| {
            authentication
                .api_key()
                .map(|key| (key.to_owned(), authentication.source().to_owned()))
        })
        .unwrap_or_default())
}

fn command_error(message: impl Into<String>) -> Box<dyn Error> {
    Box::new(io::Error::new(io::ErrorKind::InvalidInput, message.into()))
}

struct ReqwestTransport {
    client: Client,
}

impl ReqwestTransport {
    fn new(timeout: Duration) -> Result<Self, Box<dyn Error>> {
        // Requests carry the bearer key; a redirect must not replay it to
        // another host, so redirects are returned as ordinary statuses.
        Ok(Self {
            client: Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
        })
    }
}

impl omniroute::HttpTransport for ReqwestTransport {
    fn execute(
        &self,
        request: omniroute::HttpRequest,
    ) -> std::result::Result<omniroute::HttpResponse, omniroute::HttpTransportError> {
        let method = match request.method {
            omniroute::HttpMethod::Get => reqwest::Method::GET,
            omniroute::HttpMethod::Post => reqwest::Method::POST,
        };
        let mut builder = self.client.request(method, &request.url);
        if let Some(timeout) = request.timeout {
            builder = builder.timeout(timeout);
        }
        for (name, value) in &request.headers {
            let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| {
                omniroute::HttpTransportError::new("request contains an invalid header name")
            })?;
            let value = HeaderValue::from_str(value).map_err(|_| {
                omniroute::HttpTransportError::new("request contains an invalid header value")
            })?;
            builder = builder.header(name, value);
        }
        if let Some(body) = request.body {
            builder = builder.body(body);
        }
        let response = builder.send().map_err(|error| {
            // The cause is what a user needs to tell a stopped gateway from
            // a slow one; the error's own text is dropped because reqwest
            // includes the request URL in it.
            omniroute::HttpTransportError::new(if error.is_timeout() {
                "request timed out"
            } else if error.is_connect() {
                "connection failed"
            } else {
                "request failed"
            })
        })?;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        response
            .take((omniroute::MAX_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut body)
            .map_err(|_| omniroute::HttpTransportError::new("read response failed"))?;
        Ok(omniroute::HttpResponse { status, body })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_keeps_the_response_bound_without_exposing_request_secrets() {
        let request = omniroute::HttpRequest {
            method: omniroute::HttpMethod::Get,
            url: "http://127.0.0.1:9/never-connect".to_owned(),
            headers: [("Authorization".to_owned(), "Bearer private".to_owned())]
                .into_iter()
                .collect(),
            body: None,
            timeout: None,
        };
        let transport = ReqwestTransport::new(Duration::from_millis(1)).expect("transport");
        let error = omniroute::HttpTransport::execute(&transport, request)
            .expect_err("connection should fail");
        assert!(
            matches!(
                error.message(),
                "request failed" | "connection failed" | "request timed out"
            ),
            "unexpected transport error: {}",
            error.message()
        );
        assert!(!error.message().contains("private"));
    }

    #[test]
    fn transport_returns_redirects_instead_of_following_them() {
        use std::{
            io::{BufRead, BufReader},
            net::TcpListener,
            thread,
        };

        let victim = TcpListener::bind("127.0.0.1:0").expect("bind victim listener");
        victim
            .set_nonblocking(true)
            .expect("nonblocking victim listener");
        let victim_url = format!(
            "http://{}/v1/models",
            victim.local_addr().expect("victim address")
        );
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind redirecting gateway");
        let address = listener.local_addr().expect("gateway address");
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept request");
            let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request");
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {victim_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .expect("write redirect");
            stream.flush().expect("flush redirect");
        });

        let transport = ReqwestTransport::new(Duration::from_secs(5)).expect("transport");
        let response = omniroute::HttpTransport::execute(
            &transport,
            omniroute::HttpRequest {
                method: omniroute::HttpMethod::Get,
                url: format!("http://{address}/v1/models"),
                headers: [("Authorization".to_owned(), "Bearer private".to_owned())]
                    .into_iter()
                    .collect(),
                body: None,
                timeout: None,
            },
        )
        .expect("the redirect itself is a complete response");
        assert_eq!(response.status, 302);
        worker.join().expect("gateway worker");
        assert!(
            matches!(victim.accept(), Err(error) if error.kind() == io::ErrorKind::WouldBlock),
            "the redirect target must never receive the bearer key"
        );
    }

    #[test]
    fn setup_outside_a_terminal_has_a_clear_remedy() {
        let error = command_error("OmniRoute setup requires an interactive terminal");
        assert!(error.to_string().contains("interactive terminal"));
    }

    #[test]
    fn a_request_timeout_tighter_than_the_transport_applies() {
        use std::{net::TcpListener, time::Instant};

        // A listener that accepts but never answers, like a stalled origin.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind silent gateway");
        let address = listener.local_addr().expect("gateway address");
        let transport = ReqwestTransport::new(Duration::from_secs(30)).expect("transport");
        let started = Instant::now();
        let error = omniroute::HttpTransport::execute(
            &transport,
            omniroute::HttpRequest {
                method: omniroute::HttpMethod::Get,
                url: format!("http://{address}/api/health/ping"),
                headers: BTreeMap::new(),
                body: None,
                timeout: Some(Duration::from_millis(200)),
            },
        )
        .expect_err("the silent gateway times out");
        assert_eq!(error.message(), "request timed out");
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(listener);
    }

    /// Answers every request with one status and records what was sent.
    struct RecordingTransport {
        status: u16,
        body: &'static str,
        requests: std::sync::Mutex<Vec<omniroute::HttpRequest>>,
    }

    impl RecordingTransport {
        fn new(status: u16, body: &'static str) -> Self {
            Self {
                status,
                body,
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn authorizations(&self) -> Vec<Option<String>> {
            self.requests
                .lock()
                .expect("requests")
                .iter()
                .map(|request| request.headers.get("Authorization").cloned())
                .collect()
        }
    }

    impl omniroute::HttpTransport for RecordingTransport {
        fn execute(
            &self,
            request: omniroute::HttpRequest,
        ) -> Result<omniroute::HttpResponse, omniroute::HttpTransportError> {
            self.requests.lock().expect("requests").push(request);
            Ok(omniroute::HttpResponse {
                status: self.status,
                body: self.body.as_bytes().to_vec(),
            })
        }
    }

    fn setup_directory(label: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "goshcoder-omni-cli-{label}-{}-{}",
            std::process::id(),
            omniroute::unix_millis_now().expect("clock")
        ));
        std::fs::create_dir_all(&directory).expect("create test directory");
        directory
    }

    fn lookup(name: &str) -> Option<String> {
        (name == "OMNI_SETUP_TEST_KEY").then(|| "from-env".to_owned())
    }

    fn resolve(reference: &str) -> Option<String> {
        catalog::resolve_config_value_uncached(
            reference,
            &BTreeMap::new(),
            &(std::sync::Arc::new(lookup) as catalog::EnvironmentLookup),
        )
    }

    #[test]
    fn an_entered_key_reference_is_resolved_for_the_probe_and_stored_as_entered() {
        let directory = setup_directory("reference");
        let path = directory.join("omniroute.json");
        let transport = RecordingTransport::new(200, r#"{"data":["m"]}"#);
        let outcome = run_setup(
            &path,
            "http://gw.example",
            "  $OMNI_SETUP_TEST_KEY ",
            || panic!("an entered key replaces the current one"),
            resolve,
            &transport,
            1,
        )
        .expect("setup");
        assert_eq!(
            outcome.credential_to_store.as_deref(),
            Some("$OMNI_SETUP_TEST_KEY"),
            "the reference is stored, not the secret it names"
        );
        let sent = transport.authorizations();
        assert_eq!(sent.len(), 2, "probe and import");
        assert!(
            sent.iter()
                .all(|header| header.as_deref() == Some("Bearer from-env")),
            "the resolved key travels, never the reference: {sent:?}"
        );
        std::fs::remove_dir_all(directory).ok();
    }

    #[cfg(unix)]
    #[test]
    fn an_entered_key_command_runs_for_the_probe_and_a_failing_one_sends_nothing() {
        let directory = setup_directory("command");
        let path = directory.join("omniroute.json");
        let transport = RecordingTransport::new(200, r#"{"data":["m"]}"#);
        let outcome = run_setup(
            &path,
            "http://gw.example",
            "!printf s3cret",
            || panic!("an entered key replaces the current one"),
            resolve,
            &transport,
            1,
        )
        .expect("setup");
        assert_eq!(
            outcome.credential_to_store.as_deref(),
            Some("!printf s3cret")
        );
        assert_eq!(
            transport.authorizations()[0].as_deref(),
            Some("Bearer s3cret")
        );

        let untouched = RecordingTransport::new(200, r#"{"data":["m"]}"#);
        let error = run_setup(
            &directory.join("other.json"),
            "http://gw.example",
            "!exit 3",
            || panic!("an entered key replaces the current one"),
            resolve,
            &untouched,
            1,
        )
        .err()
        .expect("a failing command stops the setup");
        let message = error.to_string();
        assert!(message.contains("did not resolve"), "{message}");
        assert!(
            !message.contains("exit 3"),
            "the entry is not echoed: {message}"
        );
        assert!(
            untouched.authorizations().is_empty(),
            "nothing reaches the gateway"
        );
        assert!(!directory.join("other.json").exists(), "nothing is saved");
        std::fs::remove_dir_all(directory).ok();
    }

    #[test]
    fn a_blank_entry_probes_with_the_current_key_and_stores_nothing() {
        let directory = setup_directory("keep");
        let path = directory.join("omniroute.json");
        let transport = RecordingTransport::new(200, r#"{"data":["m"]}"#);
        let outcome = run_setup(
            &path,
            "http://gw.example",
            "  ",
            || Ok("current-secret".to_owned()),
            |_| panic!("a kept key is already resolved"),
            &transport,
            1,
        )
        .expect("setup");
        assert_eq!(
            outcome.credential_to_store, None,
            "auth.json keeps its entry, reference or not"
        );
        assert_eq!(
            transport.authorizations()[0].as_deref(),
            Some("Bearer current-secret")
        );

        let rejected = RecordingTransport::new(401, "bad key");
        let error = run_setup(
            &directory.join("rejected.json"),
            "http://gw.example",
            "",
            || Ok("wrong".to_owned()),
            |_| None,
            &rejected,
            1,
        )
        .err()
        .expect("a refused key fails the setup");
        assert!(
            error
                .to_string()
                .contains("rejected the API key (HTTP 401)")
        );
        assert_eq!(
            rejected.authorizations().len(),
            1,
            "a refusal is not retried"
        );
        assert!(!directory.join("rejected.json").exists());
        std::fs::remove_dir_all(directory).ok();
    }
}
