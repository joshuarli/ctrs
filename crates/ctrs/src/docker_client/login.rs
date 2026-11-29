//! `login` and `logout`: Docker's `cli/command/registry/login.go` and
//! `logout.go`. The engine checks the credentials (`POST /auth`), or, when
//! a new login gets no answer from the engine, the client checks them with
//! the registry itself, as `loginClientSide` does; they are stored as
//! [`super::auth`] stores them, and only that entry changes.
//!
//! Not implemented: Docker Hub's web-based (device code) login, which
//! Docker uses when no username is given for Docker Hub, and the
//! revocation of its OAuth refresh token at logout.

use std::io::BufRead;
use std::io::Read;

use super::api::Api;
use super::api::ApiError;
use super::api::Query;
use super::auth;
use super::auth::AuthConfig;
use super::flags::Spec;
use super::registry_client::RegistryClient;
use super::transport::RequestBody;
use super::value::parse_json;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const LOGIN_FLAGS: &[Spec] = &[Spec::value("password", Some('p'), "string"), Spec::bool("password-stdin", None), Spec::value("username", Some('u'), "string")];

const LOGIN: CommandSpec = CommandSpec {
    path: "login",
    usage: "login [OPTIONS] [SERVER]",
    help: "Authenticate to a registry.
Defaults to Docker Hub if no server is specified.

Options:
  -p, --password string   Password or Personal Access Token (PAT), or \"-\"
                          to read from stdin
      --password-stdin    Take the Password or Personal Access Token
                          (PAT) from stdin
  -u, --username string   Username
",
    flags: LOGIN_FLAGS,
    arity: Arity::AtMost(1),
    interspersed: true,
    older_help: None,
};

const LOGOUT: CommandSpec = CommandSpec {
    path: "logout",
    usage: "logout [SERVER]",
    help: "Log out from a registry.
If no server is specified, the default is defined by the daemon.
",
    flags: &[],
    arity: Arity::AtMost(1),
    interspersed: true,
    older_help: None,
};

const REGISTER_SUGGEST: &str = "Log in with your Docker ID or email address to push and pull images from Docker Hub. If you don't have a Docker ID, head over to https://hub.docker.com/ to create one.";
const PAT_SUGGEST: &str = "You can log in with your password or a Personal Access Token (PAT). Using a limited-scope PAT grants better security and is required for organizations using SSO. Learn more at https://docs.docker.com/go/access-tokens/";

pub fn login(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &LOGIN, args)? else { return Ok(()) };
    let server = parsed.args.first().cloned().unwrap_or_default();
    let mut user = parsed.last("username").unwrap_or("").to_owned();
    let mut password = parsed.last("password").unwrap_or("").to_owned();
    let mut from_stdin = parsed.bool("password-stdin");
    if parsed.is_set("password-stdin") || password == "-" {
        if parsed.is_set("password") && password != "-" {
            return Err(Failure::general("conflicting options: cannot specify both --password and --password-stdin"));
        }
        if !parsed.is_set("username") {
            return Err(Failure::general("the --password-stdin option requires --username to be set"));
        }
    }
    if parsed.is_set("username") && user.is_empty() {
        return Err(Failure::general("username is empty"));
    }
    if parsed.is_set("password") && password.is_empty() {
        return Err(Failure::general("password is empty"));
    }
    if password == "-" {
        password.clear();
        from_stdin = true;
    }
    if !password.is_empty() {
        cli.err("WARNING! Using --password via the CLI is insecure. Use --password-stdin.\n")?;
    }
    if from_stdin {
        if user.is_empty() {
            return Err(Failure::general("username is empty"));
        }
        let secret = read_secret_from_stdin()?;
        if secret.trim().is_empty() {
            return Err(Failure::general("password is empty"));
        }
        password = secret;
    }
    env_auth_warning(cli)?;
    let server_address = if !server.is_empty() && server != "docker.io" { server } else { auth::INDEX_SERVER.to_owned() };
    let is_default = server_address == auth::INDEX_SERVER;
    let address = if is_default { server_address.clone() } else { auth::convert_to_hostname(&server_address) };
    let (stored, lookup_failed) = if user.is_empty() && password.is_empty() {
        match auth::get(cli, &address) {
            Ok(found) => (AuthConfig { server_address: address.clone(), identity_token: String::new(), ..found }, false),
            Err(_) => (AuthConfig { server_address: address.clone(), ..AuthConfig::default() }, true),
        }
    } else {
        (AuthConfig { server_address: address.clone(), ..AuthConfig::default() }, false)
    };
    let mut message = String::new();
    let mut failed = lookup_failed;
    if !lookup_failed && !stored.username.is_empty() && !stored.password.is_empty() {
        match login_with_stored(cli, stored.clone())? {
            Ok(status) => message = status,
            Err(()) => failed = true,
        }
    }
    if failed || stored.username.is_empty() || stored.password.is_empty() {
        message = login_user(cli, &mut user, &mut password, &stored.username, &stored.server_address)?;
    }
    if !message.is_empty() {
        cli.out(&format!("{message}\n"))?;
    }
    Ok(())
}

/// `readSecretFromStdin`: all of stdin, less one line ending.
fn read_secret_from_stdin() -> Result<String, Failure> {
    let mut bytes = Vec::new();
    std::io::stdin().lock().read_to_end(&mut bytes).map_err(|e| Failure::general(super::errno_text(&e)))?;
    for eol in [&b"\r\n"[..], b"\n", b"\r"] {
        if let Some(stripped) = bytes.strip_suffix(eol) {
            bytes.truncate(stripped.len());
            break;
        }
    }
    String::from_utf8(bytes).map_err(|_| Failure::general("password is not valid UTF-8"))
}

/// `maybePrintEnvAuthWarning`.
fn env_auth_warning(cli: &mut Cli) -> Result<(), Failure> {
    if cli.env.get("DOCKER_AUTH_CONFIG").is_some() {
        let text = super::tui::Output::new(super::streams::STDERR, &cli.env).warning("DOCKER_AUTH_CONFIG is set and takes precedence.\nUnset DOCKER_AUTH_CONFIG to restore the CLI auth behaviour.\n");
        cli.err(&text)?;
    }
    Ok(())
}

/// `loginWithStoredCredentials`. The inner result is the login's: a
/// refused login was already reported and falls back to a fresh one.
fn login_with_stored(cli: &mut Cli, mut stored: AuthConfig) -> Result<Result<String, ()>, Failure> {
    let program = cli.program.clone();
    let mut text = "Authenticating with existing credentials...".to_owned();
    if !stored.username.is_empty() {
        text.push_str(&format!(" [Username: {}]", stored.username));
    }
    text.push('\n');
    text.push_str(&super::tui::Output::new(super::streams::STDERR, &cli.env).note(&format!("To login with a different account, run '{program} logout' followed by '{program} login'")));
    text.push_str("\n\n");
    cli.err(&text)?;
    let response = registry_login(cli, &stored)?;
    let (status, token, failed) = match response {
        Ok((status, token)) => (status, token, false),
        Err(e) => {
            let line = match &e {
                ApiError::Status { status: 401, .. } => "Stored credentials invalid or expired\n".to_owned(),
                other => format!("Login did not succeed, error: {}\n", other.message()),
            };
            cli.err(&line)?;
            (String::new(), String::new(), true)
        }
    };
    if !token.is_empty() {
        stored.password.clear();
        stored.identity_token = token;
    }
    auth::store(cli, &stored).map_err(|e| Failure::general(format!("error saving credentials: {e}")))?;
    Ok(if failed { Err(()) } else { Ok(status) })
}

/// `loginUser` and `loginWithUsernameAndPassword`.
fn login_user(cli: &mut Cli, user: &mut String, password: &mut String, default_user: &str, server_address: &str) -> Result<String, Failure> {
    if (user.is_empty() || password.is_empty()) && !super::streams::STDIN.is_terminal() {
        return Err(Failure::general("error: cannot perform an interactive login from a non-TTY device"));
    }
    if server_address == auth::INDEX_SERVER && user.is_empty() && password.is_empty() {
        return Err(Failure::general(format!("{}: web-based login to Docker Hub is not implemented; use --username, with --password-stdin", cli.program)));
    }
    prompt_for_credentials(cli, user, password, default_user, server_address)?;
    let mut auth = AuthConfig { username: user.clone(), password: password.clone(), server_address: server_address.to_owned(), ..AuthConfig::default() };
    let (status, token) = match registry_login(cli, &auth)? {
        Ok(answer) => answer,
        Err(e) if e.is_connection_failure() => login_client_side(cli, &auth)?,
        Err(e) => return Err(e.into()),
    };
    if !token.is_empty() {
        auth.password.clear();
        auth.identity_token = token;
    }
    auth::store(cli, &auth).map_err(|e| Failure::general(format!("error saving credentials: {e}")))?;
    Ok(status)
}

/// `PromptUserForCredentials` on a terminal.
fn prompt_for_credentials(cli: &mut Cli, user: &mut String, password: &mut String, default_user: &str, server_address: &str) -> Result<(), Failure> {
    *user = user.trim().to_owned();
    if user.is_empty() {
        if server_address == auth::INDEX_SERVER {
            cli.out(&format!("{REGISTER_SUGGEST}\n"))?;
            if hints_enabled(cli) {
                cli.out(&format!("{PAT_SUGGEST}\n\n"))?;
            }
        }
        let default_user = default_user.trim();
        let prompt = if default_user.is_empty() { "Username: ".to_owned() } else { format!("Username ({default_user}): ") };
        cli.out(&prompt)?;
        *user = read_line();
        if user.is_empty() {
            *user = default_user.to_owned();
        }
        if user.is_empty() {
            return Err(Failure::general("error: username is required"));
        }
    }
    if password.trim().is_empty() {
        let echo = EchoOff::new();
        if server_address == auth::INDEX_SERVER {
            let note = super::tui::Output::new(super::streams::STDERR, &cli.env).note("A Personal Access Token (PAT) can be used instead.\nTo create a PAT, visit \x1b[4mhttps://app.docker.com/settings\x1b[0m\n\n");
            cli.err(&note)?;
        }
        cli.out("Password: ")?;
        *password = read_line();
        drop(echo);
        cli.out("\n")?;
        if password.is_empty() {
            return Err(Failure::general("error: password is required"));
        }
    }
    Ok(())
}

fn read_line() -> String {
    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        Ok(_) => line.trim().to_owned(),
        Err(_) => String::new(),
    }
}

/// `hints.Enabled`.
fn hints_enabled(cli: &Cli) -> bool {
    match cli.env.get("DOCKER_CLI_HINTS") {
        Some(v) => super::flags::parse_bool(v).unwrap_or(true),
        None => true,
    }
}

/// Terminal echo off on stdin until dropped.
struct EchoOff {
    saved: Option<libc::termios>,
}

impl EchoOff {
    fn new() -> EchoOff {
        // SAFETY: `termios` is plain integers and arrays, for which all-zero
        // bits are valid; tcgetattr fills it.
        let mut saved: libc::termios = unsafe { std::mem::zeroed() };
        // SAFETY: the pointer is to a live, exclusively borrowed local.
        if unsafe { libc::tcgetattr(0, &raw mut saved) } != 0 {
            return EchoOff { saved: None };
        }
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        // SAFETY: the pointer is to a live local termios.
        let set = unsafe { libc::tcsetattr(0, libc::TCSANOW, &raw const quiet) };
        EchoOff { saved: (set == 0).then_some(saved) }
    }
}

impl Drop for EchoOff {
    fn drop(&mut self) {
        if let Some(saved) = &self.saved {
            // SAFETY: restores the attributes tcgetattr returned; the pointer
            // is to a live value.
            unsafe { libc::tcsetattr(0, libc::TCSANOW, saved) };
        }
    }
}

/// `POST /auth`: the engine's status line and any identity token. The
/// outer error is the client's own, before any request.
fn registry_login(cli: &mut Cli, auth: &AuthConfig) -> Result<Result<(String, String), ApiError>, Failure> {
    let api = cli.api()?;
    Ok(post_auth(api, auth))
}

fn post_auth(api: &mut Api, auth: &AuthConfig) -> Result<(String, String), ApiError> {
    let body = auth.json();
    let mut response = api.request("POST", "/auth", &Query::new(), RequestBody::Bytes { content_type: "application/json", data: body.as_bytes() })?;
    let bytes = response.body.read_to_end_limited(1 << 20).map_err(|e| ApiError::body(&e))?;
    let value = parse_json(&bytes).map_err(|e| ApiError::Protocol(e.0))?;
    let text = |key: &str| value.get(key).map(|v| v.text().to_owned()).unwrap_or_default();
    Ok((text("Status"), text("IdentityToken")))
}

/// `loginClientSide`: the registry checks the credentials, and Docker's
/// own status line stands for the engine's.
fn login_client_side(cli: &mut Cli, auth: &AuthConfig) -> Result<(String, String), Failure> {
    let token = RegistryClient::new(false, super::api::user_agent(), &cli.env).login(auth).map_err(Failure::general)?;
    Ok(("Login Succeeded".to_owned(), token))
}

pub fn logout(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, &LOGOUT, args)? else { return Ok(()) };
    env_auth_warning(cli)?;
    let server = parsed.args.first().cloned().unwrap_or_default();
    let is_default = server.is_empty();
    let server = if is_default { auth::INDEX_SERVER.to_owned() } else { server };
    let mut registries = vec![server.clone()];
    let mut hostname = server.clone();
    if !is_default {
        hostname = auth::convert_to_hostname(&server);
        registries.extend([hostname.clone(), format!("http://{hostname}"), format!("https://{hostname}")]);
    }
    if is_default {
        oauth_logout(cli)?;
    }
    cli.out(&format!("Removing login credentials for {hostname}\n"))?;
    let mut errors: Vec<(String, String)> = Vec::new();
    for registry in &registries {
        if let Err(e) = auth::erase(cli, registry) {
            match errors.iter_mut().find(|(r, _)| r == registry) {
                Some(slot) => slot.1 = e,
                None => errors.push((registry.clone(), e)),
            }
        }
    }
    if errors.len() == registries.len() {
        let mut text = "WARNING: could not erase credentials:\n".to_owned();
        for (registry, e) in errors {
            text.push_str(&format!("{registry}: {e}\n"));
        }
        cli.err(&text)?;
    }
    Ok(())
}

/// The OAuth part of Docker Hub's logout: tokens a web-based login stored
/// are erased. Docker also revokes the refresh token with Docker's
/// identity provider; this client does not contact it.
fn oauth_logout(cli: &mut Cli) -> Result<(), Failure> {
    let refresh_key = format!("{}refresh-token", auth::INDEX_SERVER);
    let refresh = match auth::get(cli, &refresh_key) {
        Ok(found) => found,
        Err(e) => return cli.err(&format!("WARNING: {e}\n")),
    };
    if refresh.password.is_empty() || refresh.password.split("..").count() != 2 {
        return Ok(());
    }
    let access_key = format!("{}access-token", auth::INDEX_SERVER);
    let erased = [auth::erase(cli, &access_key), auth::erase(cli, &refresh_key)];
    let errors: Vec<String> = erased.into_iter().filter_map(Result::err).collect();
    if !errors.is_empty() {
        return cli.err(&format!("WARNING: failed to erase tokens: {}\n", errors.join("\n")));
    }
    cli.err(&format!("WARNING: {}: the OAuth refresh token was erased but not revoked with Docker's identity provider\n", cli.program))
}
