//! `pull` and `push`: Docker's `cli/command/image/pull.go` and `push.go`.
//! The engine talks to the registry; the client sends the credentials the
//! selected store has for the image's registry (`X-Registry-Auth`) and
//! shows the engine's progress stream as it arrives.

use super::api::Query;
use super::auth;
use super::flags::Spec;
use super::opts;
use super::opts::Out;
use super::opts::Platform;
use super::progress;
use super::reference::Named;
use super::transport::RequestBody;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const PULL_FLAGS: &[Spec] = &[Spec::bool("all-tags", Some('a')), Spec::bool("disable-content-trust", None), Spec::value("platform", None, "string"), Spec::bool("quiet", Some('q'))];
const PUSH_FLAGS: &[Spec] = &[Spec::bool("all-tags", Some('a')), Spec::bool("disable-content-trust", None), Spec::value("platform", None, "string"), Spec::bool("quiet", Some('q'))];

const PULL: CommandSpec = CommandSpec { path: "pull", usage: "pull [OPTIONS] NAME[:TAG|@DIGEST]", help: PULL_HELP, flags: PULL_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const IMAGE_PULL: CommandSpec = CommandSpec { path: "image pull", usage: "image pull [OPTIONS] NAME[:TAG|@DIGEST]", help: PULL_HELP, flags: PULL_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const PUSH: CommandSpec = CommandSpec { path: "push", usage: "push [OPTIONS] NAME[:TAG]", help: PUSH_HELP, flags: PUSH_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };
const IMAGE_PUSH: CommandSpec = CommandSpec { path: "image push", usage: "image push [OPTIONS] NAME[:TAG]", help: PUSH_HELP, flags: PUSH_FLAGS, arity: Arity::Exactly(1), interspersed: true, older_help: None };

const CONTENT_TRUST_DEPRECATED: &str = "Flag --disable-content-trust has been deprecated, support for docker content trust was removed\n";

pub fn pull(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_pull(cli, &PULL, args)
}

pub fn image_pull(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_pull(cli, &IMAGE_PULL, args)
}

fn run_pull(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    if parsed.is_set("disable-content-trust") {
        cli.out(CONTENT_TRUST_DEPRECATED)?;
    }
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.32")?;
    let (all, quiet) = (parsed.bool("all-tags"), parsed.bool("quiet"));
    let mut named = Named::parse(&parsed.args[0]).map_err(Failure::general)?;
    if all && !named.is_name_only() {
        return Err(Failure::general("tag can't be used with --all-tags/-a"));
    }
    if !all && named.is_name_only() {
        named = named.tag_name_only();
        if !quiet {
            cli.out("Using default tag: latest\n")?;
        }
    }
    let platform = opts::platform_flag(cli, &parsed).map_err(Failure::general)?;
    let tags = if all { Tags::All } else { Tags::One };
    pull_image(cli, &named, tags, platform.as_ref(), if quiet { &Out::Discard } else { &Out::Stdout })?;
    cli.out(&format!("{}\n", named.full()))
}

/// Which tags a pull asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tags {
    /// The reference's tag or digest, or `latest`.
    One,
    /// Every tag of the repository (`--all-tags`).
    All,
}

/// moby's `ImagePull` as the CLI's `pull`, `create` and `run` make it:
/// `POST /images/create` for `named` with the selected store's
/// credentials for its registry, and the progress shown on `out`.
pub fn pull_image(cli: &mut Cli, named: &Named, tags: Tags, platform: Option<&Platform>, out: &Out) -> Result<(), Failure> {
    let registry_auth = auth::header_for_domain(cli, &named.domain)?;
    let mut query = Query::new();
    query.push("fromImage", named.name());
    if tags == Tags::One {
        query.push("tag", named.api_tag());
    }
    if let Some(p) = platform {
        query.push("platform", p.path());
    }
    let headers = [("X-Registry-Auth".to_owned(), registry_auth)];
    let api = cli.api()?;
    let response = api.request_with("POST", "/images/create", &query, &headers, RequestBody::Empty)?;
    progress::display(cli, response.body, out, |_| {})
}

pub fn push(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_push(cli, &PUSH, args)
}

pub fn image_push(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_push(cli, &IMAGE_PUSH, args)
}

/// A note the engine's auxiliary messages ask for, printed after the
/// stream as Docker's `handleAux` does.
fn push_note(aux: &serde_json::Value) -> Option<String> {
    if aux.get("manifestPushedInsteadOfIndex").and_then(serde_json::Value::as_bool) == Some(true) {
        let digest = |key: &str| aux.get(key).and_then(|d| d.get("digest")).and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
        return Some(format!("Not all multiplatform-content is present and only the available single-platform image was pushed\n{} -> {}", digest("originalIndex"), digest("selectedManifest")));
    }
    if aux.get("contentMissing").and_then(serde_json::Value::as_bool) == Some(true) {
        return Some("You're trying to push a manifest list/index which \n\t\t\t\treferences multiple platform specific manifests, but not all of them are available locally\n\t\t\t\tor available to the remote repository.\n\n\t\t\t\tMake sure you have all the referenced content and try again.\n\n\t\t\t\tYou can also push only a single platform specific manifest directly by specifying the platform you want to push with the --platform flag.".to_owned());
    }
    None
}

fn run_push(cli: &mut Cli, spec: &CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    if parsed.is_set("disable-content-trust") {
        cli.out(CONTENT_TRUST_DEPRECATED)?;
    }
    opts::require_version(cli, parsed.is_set("platform"), "platform", "1.46")?;
    let (all, quiet) = (parsed.bool("all-tags"), parsed.bool("quiet"));
    let mut platform = None;
    if let Some(p) = parsed.last("platform").filter(|p| !p.is_empty()) {
        match Platform::parse(p) {
            Ok(parsed_platform) => platform = Some(parsed_platform),
            Err(e) => {
                cli.err(&format!("Invalid platform {p}"))?;
                return Err(Failure::general(e));
            }
        }
        let note = super::tui::Output::new(super::streams::STDOUT, &cli.env).note("Using --platform pushes only the specified platform manifest of a multi-platform image index.\nOther components, like attestations, will not be included.\nTo push the complete multi-platform image, remove the --platform flag.\n");
        cli.out(&note)?;
    }
    let mut named = Named::parse(&parsed.args[0]).map_err(Failure::general)?;
    if all && !named.is_name_only() {
        return Err(Failure::general("tag can't be used with --all-tags/-a"));
    }
    if !all && named.is_name_only() {
        named = named.tag_name_only();
        if !quiet {
            cli.out("Using default tag: latest\n")?;
        }
    }
    let registry_auth = auth::header_for_domain(cli, &named.domain)?;
    if named.digest.is_some() {
        return Err(Failure::general("cannot push a digest reference"));
    }
    let mut query = Query::new();
    if !all && let Some(tag) = &named.clone().tag_name_only().tag {
        query.push("tag", tag.clone());
    }
    if let Some(p) = &platform {
        let api = cli.api()?;
        api.ping();
        if super::api::version_less(api.version(), "1.46") {
            return Err(Failure::general(format!("\"platform\" requires API version 1.46, but the Docker daemon API version is {}", api.version())));
        }
        query.push("platform", p.json());
    }
    let headers = [("X-Registry-Auth".to_owned(), registry_auth)];
    let api = cli.api()?;
    let response = api.request_with("POST", &format!("/images/{}/push", named.name()), &query, &headers, RequestBody::Empty)?;
    let out = if quiet { Out::Discard } else { Out::Stdout };
    let mut notes = Vec::new();
    let shown = progress::display(cli, response.body, &out, |aux| notes.extend(push_note(aux)));
    if shown.is_ok() && quiet {
        cli.out(&format!("{}\n", named.full()))?;
    }
    let output = super::tui::Output::new(super::streams::STDOUT, &cli.env);
    for note in &notes {
        cli.out(&output.note(note))?;
    }
    shown
}

const PULL_HELP: &str = "Download an image from a registry

Aliases:
  {program} image pull, {program} pull

Options:
  -a, --all-tags          Download all tagged images in the repository
      --platform string   Set platform if server is multi-platform capable
  -q, --quiet             Suppress verbose output
";

const PUSH_HELP: &str = "Upload an image to a registry

Aliases:
  {program} image push, {program} push

Options:
  -a, --all-tags          Push all tags of an image to the repository
      --platform string   Push a platform-specific manifest as a
                          single-platform image to the registry.
                          Image index won't be pushed, meaning that other
                          manifests, including attestations won't be
                          preserved.
                          'os[/arch[/variant]]': Explicit platform (eg.
                          linux/amd64)
  -q, --quiet             Suppress verbose output
";
