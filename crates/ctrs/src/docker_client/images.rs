//! `images` and `image ls`: Docker's `cli/command/image/list.go`,
//! `tree.go` and `formatter/image.go`. The tree view prints its plain
//! (non-terminal) form on every output.

use super::api::Query;
use super::flags::Spec;
use super::format;
use super::reference::Named;
use super::ps;
use super::tabwriter::display_width;
use super::value::parse_json;
use super::value::Value;
use super::Arity;
use super::Cli;
use super::CommandSpec;
use super::Failure;

const FLAGS: &[Spec] = &[
    Spec::bool("all", Some('a')),
    Spec::bool("digests", None),
    Spec::value("filter", Some('f'), "filter"),
    Spec::value("format", None, "string"),
    Spec::bool("no-trunc", None),
    Spec::bool("quiet", Some('q')),
    Spec::bool("tree", None),
];

const HELP: &str = "List images

Aliases:
  {program} image ls, {program} image list, {program} images

Options:
  -a, --all             Show all images (default hides intermediate and
                        dangling images)
      --digests         Show digests
  -f, --filter filter   Filter output based on conditions provided
      --format string   Format output using a custom template:
                        'table':            Print output in table format
                        with column headers (default)
                        'table TEMPLATE':   Print output in table format
                        using the given Go template
                        'json':             Print in JSON format
                        'TEMPLATE':         Print output using the given
                        Go template.
                        Refer to https://docs.docker.com/go/formatting/
                        for more information about formatting output with
                        templates
      --no-trunc        Don't truncate output
  -q, --quiet           Only show image IDs
      --tree            List multi-platform images as a tree (EXPERIMENTAL)
";

const IMAGES: CommandSpec = CommandSpec { path: "images", usage: "images [OPTIONS] [REPOSITORY[:TAG]]", help: HELP, flags: FLAGS, arity: Arity::AtMost(1), interspersed: true, older_help: None };
const LS: CommandSpec = CommandSpec { path: "image ls", usage: "image ls [OPTIONS] [REPOSITORY[:TAG]]", help: HELP, flags: FLAGS, arity: Arity::AtMost(1), interspersed: true, older_help: None };

const DEFAULT_TABLE: &str = "table {{.Repository}}\t{{.Tag}}\t{{.ID}}\t{{if .CreatedSince }}{{.CreatedSince}}{{else}}N/A{{end}}\t{{.Size}}";
const DEFAULT_TABLE_DIGEST: &str = "table {{.Repository}}\t{{.Tag}}\t{{.Digest}}\t{{.ID}}\t{{if .CreatedSince }}{{.CreatedSince}}{{else}}N/A{{end}}\t{{.Size}}";

pub fn run(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    list(cli, &IMAGES, args, true)
}

pub fn run_ls(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    list(cli, &LS, args, false)
}

fn list(cli: &mut Cli, spec: &CommandSpec, args: &[String], called_as_images: bool) -> Result<(), Failure> {
    let Some(parsed) = super::parse_command(cli, spec, args)? else { return Ok(()) };
    let mut filters = ps::filters(cli, spec, &parsed.all("filter"))?;
    let match_name = parsed.args.first().cloned().unwrap_or_default();
    if !match_name.is_empty() {
        match filters.iter_mut().find(|(n, _)| n == "reference") {
            Some((_, vals)) => {
                if !vals.contains(&match_name) {
                    vals.push(match_name.clone());
                    vals.sort();
                }
            }
            None => {
                filters.push(("reference".to_owned(), vec![match_name.clone()]));
                filters.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
    }
    let (quiet, all, no_trunc, digests, tree) = (parsed.bool("quiet"), parsed.bool("all"), parsed.bool("no-trunc"), parsed.bool("digests"), parsed.bool("tree"));
    let mut format = parsed.last("format").unwrap_or("").to_owned();
    let conflict = if quiet {
        Some("--quiet")
    } else if no_trunc {
        Some("--no-trunc")
    } else if digests {
        Some("--show-digest")
    } else if !format.is_empty() {
        Some("--format")
    } else {
        None
    };
    let mut use_tree = conflict.is_none();
    if let (Some(flag), true) = (conflict, tree) {
        return Err(Failure::general(format!("{flag} is not yet supported with --tree")));
    }
    let mut query = Query::new();
    if !filters.is_empty() {
        query.push("filters", ps::filters_json(&filters));
    }
    if all {
        query.push("all", "1");
    }
    let api = cli.api()?;
    if use_tree {
        api.ping();
        if !super::api::version_less(api.version(), "1.47") {
            query.push("manifests", "1");
        }
    }
    let body = api.get_body("/images/json", &query, 256 << 20)?;
    let images = parse_json(&body).map_err(|e| Failure::general(e.0))?;
    let mut images: Vec<Value> = images.as_list().to_vec();
    let dangling_filter = filters.iter().find(|(n, _)| n == "dangling").map(|(_, v)| v.clone());
    if !all && dangling_filter.as_ref().is_none_or(|v| v.iter().any(|x| x == "false")) {
        images.retain(|img| !list_dangling(img));
    }
    if format.is_empty() {
        match cli.config.images_format.clone() {
            Some(f) if !quiet && !tree => {
                format = f;
                use_tree = false;
            }
            _ => format = "table".to_owned(),
        }
    }
    let count = if use_tree {
        let text = tree_view(&images, tree, Look::stdout(cli));
        cli.out(&text)?;
        tree_rows(&images, tree)
    } else {
        let format = image_format(&format, quiet, digests);
        let need_digest = digests || format.contains("{{.Digest}}");
        let mut rows = Vec::new();
        for img in &images {
            rows.extend(image_rows(img, !no_trunc, need_digest, digests));
        }
        format::write(cli, &format, &header(), &rows)?;
        images.len()
    };
    if count == 0 && !match_name.is_empty() && called_as_images && matches!(match_name.as_str(), "build" | "history" | "import" | "inspect" | "list" | "load" | "ls" | "prune" | "pull" | "push" | "rm" | "save" | "tag") {
        let hint = format!("No images found matching \"{match_name}\": did you mean \"{} image {match_name}\"?\n", cli.program);
        cli.err(&hint)?;
    }
    Ok(())
}

fn tags(img: &Value, key: &str) -> Vec<String> {
    img.get(key).map(Value::as_list).unwrap_or_default().iter().map(|t| t.text().to_owned()).collect()
}

/// `list.go`'s `isDangling`.
fn list_dangling(img: &Value) -> bool {
    let repo_tags = tags(img, "RepoTags");
    let repo_digests = tags(img, "RepoDigests");
    repo_tags.is_empty() || (repo_tags == ["<none>:<none>"] && repo_digests == ["<none>@<none>"])
}

/// `formatter/image.go`'s `isDangling`.
pub fn format_dangling(img: &Value) -> bool {
    let repo_tags = tags(img, "RepoTags");
    let repo_digests = tags(img, "RepoDigests");
    (repo_tags.is_empty() && repo_digests.is_empty()) || (repo_tags == ["<none>:<none>"] && repo_digests == ["<none>@<none>"])
}

/// `formatter.NewImageFormat`.
fn image_format(source: &str, quiet: bool, digest: bool) -> String {
    match source {
        "table" => {
            return if quiet {
                "{{.ID}}".to_owned()
            } else if digest {
                DEFAULT_TABLE_DIGEST.to_owned()
            } else {
                DEFAULT_TABLE.to_owned()
            };
        }
        "raw" => {
            return if quiet {
                "image_id: {{.ID}}".to_owned()
            } else if digest {
                "repository: {{ .Repository }}\ntag: {{.Tag}}\ndigest: {{.Digest}}\nimage_id: {{.ID}}\ncreated_at: {{.CreatedAt}}\nvirtual_size: {{.Size}}\n".to_owned()
            } else {
                "repository: {{ .Repository }}\ntag: {{.Tag}}\nimage_id: {{.ID}}\ncreated_at: {{.CreatedAt}}\nvirtual_size: {{.Size}}\n".to_owned()
            };
        }
        _ => {}
    }
    let mut format = source.to_owned();
    if format::is_table(&format) && digest && !format.contains("{{.Digest}}") {
        format.push_str("\t{{.Digest}}");
    }
    format
}

pub fn header() -> Value {
    format::header(&[
        ("ID", "IMAGE ID"),
        ("Repository", "REPOSITORY"),
        ("Tag", "TAG"),
        ("Digest", "DIGEST"),
        ("CreatedSince", "CREATED"),
        ("CreatedAt", "CREATED AT"),
        ("Size", "SIZE"),
        ("Containers", "CONTAINERS"),
        ("SharedSize", "SHARED SIZE"),
        ("UniqueSize", "UNIQUE SIZE"),
    ])
}

/// One row per repository and tag (and digest, when shown), as
/// `imageFormatTaggedAndDigest` makes them. Docker walks repositories in
/// Go map order, which varies between runs; here they keep the engine's
/// order.
fn image_rows(img: &Value, trunc: bool, need_digest: bool, show_digests: bool) -> Vec<Value> {
    if format_dangling(img) {
        return vec![image_context(img, trunc, "<none>", "<none>", "<none>")];
    }
    let mut repo_tags: Vec<(String, Vec<String>)> = Vec::new();
    for t in tags(img, "RepoTags") {
        let Ok(r) = Named::parse(&t) else { continue };
        let Some(tag) = r.tag.clone().filter(|_| r.digest.is_none()) else { continue };
        let name = r.familiar_name();
        match repo_tags.iter_mut().find(|(n, _)| *n == name) {
            Some((_, list)) => list.push(tag),
            None => repo_tags.push((name, vec![tag])),
        }
    }
    let mut repo_digests: Vec<(String, Vec<String>)> = Vec::new();
    for d in tags(img, "RepoDigests") {
        let Ok(r) = Named::parse(&d) else { continue };
        let Some(digest) = r.digest.clone() else { continue };
        let name = r.familiar_name();
        match repo_digests.iter_mut().find(|(n, _)| *n == name) {
            Some((_, list)) => list.push(digest),
            None => repo_digests.push((name, vec![digest])),
        }
    }
    let mut rows = Vec::new();
    for (repo, tag_list) in &repo_tags {
        let digests = match repo_digests.iter().position(|(n, _)| n == repo) {
            Some(i) => repo_digests.remove(i).1,
            None => Vec::new(),
        };
        let digests = if need_digest { digests } else { Vec::new() };
        for tag in tag_list {
            if digests.is_empty() {
                rows.push(image_context(img, trunc, repo, tag, "<none>"));
                continue;
            }
            for d in &digests {
                rows.push(image_context(img, trunc, repo, tag, d));
            }
        }
    }
    for (repo, digests) in &repo_digests {
        if show_digests {
            for d in digests {
                rows.push(image_context(img, trunc, repo, "<none>", d));
            }
        } else {
            rows.push(image_context(img, trunc, repo, "<none>", ""));
        }
    }
    rows
}

fn int(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

pub fn image_context(img: &Value, trunc: bool, repo: &str, tag: &str, digest: &str) -> Value {
    let id = img.get("Id").map(|v| v.text().to_owned()).unwrap_or_default();
    let created = int(img, "Created");
    let size = int(img, "Size");
    let shared = int(img, "SharedSize");
    let containers = int(img, "Containers");
    let fields = vec![
        ("ID", Value::Str(if trunc { format::truncate_id(&id) } else { id })),
        ("Repository", Value::str(repo)),
        ("Tag", Value::str(tag)),
        ("Digest", Value::str(digest)),
        ("CreatedSince", Value::Str(format::since(created))),
        ("CreatedAt", Value::Str(format::local_time(created))),
        ("Size", Value::Str(format::human_size_precision(size as f64, 3))),
        ("Containers", Value::Str(if containers == -1 { "N/A".to_owned() } else { containers.to_string() })),
        ("SharedSize", Value::Str(if shared == -1 { "N/A".to_owned() } else { format::human_size_precision(shared as f64, 4) })),
        ("UniqueSize", Value::Str(if size == -1 || shared == -1 { "N/A".to_owned() } else { format::human_size_precision((size - shared) as f64, 4) })),
    ];
    format::context("*formatter.imageContext", fields, Vec::new())
}

struct Details {
    id: String,
    disk_usage: String,
    in_use: bool,
    content_size: String,
}

struct TopImage {
    names: Vec<String>,
    details: Details,
    /// `(platform, available, details)`.
    children: Vec<(String, bool, Details)>,
}

fn build_tree(images: &[Value], expanded: bool) -> (Vec<TopImage>, bool) {
    let mut view = Vec::new();
    let mut spacing = false;
    for img in images {
        let mut in_use = int(img, "Containers") > 0;
        let mut total_content = 0;
        let mut children = Vec::new();
        for m in img.get("Manifests").map(Value::as_list).unwrap_or_default() {
            total_content += m.get("Size").map_or(0, |s| int(s, "Content"));
            if m.get("Kind").map(Value::text) != Some("image") {
                continue;
            }
            let data = m.get("ImageData");
            let child_in_use = data.and_then(|d| d.get("Containers")).is_some_and(|c| !c.as_list().is_empty());
            in_use |= child_in_use;
            if !expanded {
                continue;
            }
            let platform = data.and_then(|d| d.get("Platform"));
            let field = |k: &str| platform.and_then(|p| p.get(k)).map(|v| v.text().to_owned()).unwrap_or_default();
            let parts: Vec<String> = [field("os"), field("architecture"), field("variant")].into_iter().filter(|s| !s.is_empty()).collect();
            let size = m.get("Size");
            let available = m.get("Available").is_none_or(Value::truthy);
            children.push((
                parts.join("/"),
                available,
                Details {
                    id: m.get("ID").map(|v| v.text().to_owned()).unwrap_or_default(),
                    disk_usage: format::human_size_precision(size.map_or(0, |s| int(s, "Total")) as f64, 3),
                    in_use: child_in_use,
                    content_size: format::human_size_precision(size.map_or(0, |s| int(s, "Content")) as f64, 3),
                },
            ));
            spacing = true;
        }
        let details = || Details {
            id: img.get("Id").map(|v| v.text().to_owned()).unwrap_or_default(),
            disk_usage: format::human_size_precision(int(img, "Size") as f64, 3),
            in_use,
            content_size: format::human_size_precision(total_content as f64, 3),
        };
        let mut sorted = tags(img, "RepoTags");
        sorted.sort();
        if expanded {
            view.push(TopImage { names: sorted, details: details(), children });
            continue;
        }
        if sorted.is_empty() {
            view.push(TopImage { names: Vec::new(), details: details(), children: Vec::new() });
        }
        for tag in sorted {
            view.push(TopImage { names: vec![tag], details: details(), children: Vec::new() });
        }
    }
    view.sort_by(|a, b| {
        let (na, nb) = (a.names.first().map_or("", String::as_str), b.names.first().map_or("", String::as_str));
        match (na.is_empty(), nb.is_empty()) {
            (false, true) => std::cmp::Ordering::Less,
            (true, false) => std::cmp::Ordering::Greater,
            _ => na.cmp(nb),
        }
    });
    (view, spacing)
}

fn tree_rows(images: &[Value], expanded: bool) -> usize {
    build_tree(images, expanded).0.len()
}

/// How the tree is drawn: `tui.Output` for stdout and its width.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub terminal: bool,
    pub color: bool,
    pub width: usize,
}

impl Look {
    fn stdout(cli: &Cli) -> Look {
        let out = super::streams::STDOUT;
        let terminal = out.is_terminal();
        Look { terminal, color: terminal && cli.env.get_os("NO_COLOR").is_none(), width: usize::from(out.size().1) }
    }
}

const RESET: &str = "\x1b[0m";

/// An `aec` color, or `ColorNone`.
fn paint(color: Option<&str>, text: &str) -> String {
    match color {
        Some(sgr) => format!("{sgr}{text}{RESET}"),
        None => text.to_owned(),
    }
}

/// `tui.Ellipsis` on uncolored text: cut to `length` characters, the last
/// one `…`.
fn tui_ellipsis(text: &str, length: usize) -> String {
    let mut out: String = text.chars().take(length.saturating_sub(1)).collect();
    if text.chars().count() >= length {
        out.push('\u{2026}');
    } else {
        out = text.to_owned();
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Align {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Id,
    DiskUsage,
    ContentSize,
    Extra,
}

struct Column {
    title: &'static str,
    width: usize,
    align: Align,
    field: Field,
}

impl Column {
    /// `imgColumn.Print`: padded to the column, cut with an ellipsis
    /// except in the name column.
    fn print(&self, color: Option<&str>, text: &str) -> String {
        let width = display_width(&strip_ansi(text));
        if width > self.width {
            if self.field == Field::Name {
                return paint(color, text);
            }
            return paint(color, &tui_ellipsis(text, self.width));
        }
        let fill = " ".repeat(self.width - width);
        match self.align {
            Align::Left => format!("{}{fill}", paint(color, text)),
            Align::Right => format!("{fill}{}", paint(color, text)),
        }
    }
}

/// `cleanANSI`: text without its escape sequences.
fn strip_ansi(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find('\x1b') {
        out.push_str(&rest[..at]);
        match rest[at..].find('m') {
            Some(end) => rest = &rest[at + end + 1..],
            None => {
                rest = &rest[at..];
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// `printImageTree`: the legend on a terminal of known width, the columns
/// fitted to that width, colors unless `NO_COLOR`, and the in-use chip.
fn tree_view(images: &[Value], expanded: bool, look: Look) -> String {
    let (view, spacing) = build_tree(images, expanded);
    let color = |sgr: &'static str| look.color.then_some(sgr);
    let (top_name, normal, untagged, title, faint) = (color("\x1b[34m\x1b[1m"), color("\x1b[39m"), color("\x1b[39m\x1b[2m"), color("\x1b[39m\x1b[1m"), color("\x1b[39m\x1b[2m"));
    let limit_width = look.width == 0;
    let width = if look.terminal && look.width < 20 { 20 } else { look.width };
    let chip = if look.color { "\x1b[38;5;0m\x1b[48;5;14m U \x1b[0m" } else { "U" };
    let placeholder = if look.color { "   " } else { " " };
    let in_use_shown = view.iter().any(|i| i.details.in_use || i.children.iter().any(|(_, _, d)| d.in_use));
    let mut out = String::new();
    if !limit_width {
        let header = if look.color { "\x1b[1m\x1b[106m\x1b[30mi\x1b[0m\x1b[0m \x1b[96mInfo \u{2192} \x1b[0m\x1b[0m" } else { " Info -> " };
        let legend = format!("{header} {chip} In Use");
        let pad = width.saturating_sub(display_width(&strip_ansi(&legend)));
        out.push_str(&format!("{}{legend}\n", " ".repeat(pad)));
    }
    let extra_width = if in_use_shown { display_width(&strip_ansi(chip)).max(5) } else { 5 };
    let mut columns = vec![
        Column { title: "Image", width: 0, align: Align::Left, field: Field::Name },
        Column { title: "ID", width: 12, align: Align::Left, field: Field::Id },
        Column { title: "Disk usage", width: 10, align: Align::Right, field: Field::DiskUsage },
        Column { title: "Content size", width: 12, align: Align::Right, field: Field::ContentSize },
        Column { title: "Extra", width: extra_width, align: Align::Left, field: Field::Extra },
    ];
    let mut name_width = width as isize;
    if name_width > 0 {
        for idx in 1..columns.len() {
            let d = (columns[idx].width + 3) as isize;
            if name_width - d < 12 {
                columns.truncate(idx);
                break;
            }
            name_width -= d;
        }
    }
    let mut widest = "Image".len();
    for img in &view {
        if img.names.is_empty() {
            widest = widest.max("<untagged>".len());
        }
        for n in &img.names {
            widest = widest.max(n.len());
        }
        for (platform, _, _) in &img.children {
            widest = widest.max(platform.len() + "└─ ".len());
        }
    }
    columns[0].width = if width == 0 || name_width > widest as isize { widest } else { name_width.max(0) as usize };
    let value = |field: Field, d: &Details| match field {
        Field::Name => String::new(),
        Field::Id => format::truncate_id(&d.id),
        Field::DiskUsage => d.disk_usage.clone(),
        Field::ContentSize => d.content_size.clone(),
        Field::Extra if in_use_shown => (if d.in_use { chip } else { placeholder }).to_owned(),
        Field::Extra => String::new(),
    };
    let details = |out: &mut String, clr: Option<&str>, d: &Details| {
        for column in &columns[1..] {
            out.push_str("   ");
            let clr = if column.field == Field::Extra { None } else { clr };
            out.push_str(&column.print(clr, &value(column.field, d)));
        }
    };
    let heads: Vec<String> = columns.iter().map(|c| c.print(title, &c.title.to_uppercase())).collect();
    out.push_str(&heads.join("   "));
    out.push('\n');
    let first = &columns[0];
    for img in &view {
        if img.names.is_empty() {
            out.push_str(&first.print(untagged, "<untagged>"));
        }
        for (i, name) in img.names.iter().enumerate() {
            let last = i + 1 == img.names.len();
            let multiline = display_width(name) > first.width;
            out.push_str(&first.print(top_name, name));
            if !last || multiline {
                out.push('\n');
            }
            if multiline && last {
                out.push_str(&" ".repeat(first.width));
            }
        }
        details(&mut out, normal, &img.details);
        if !img.children.is_empty() || spacing {
            out.push('\n');
        }
        for (i, (platform, available, d)) in img.children.iter().enumerate() {
            let clr = if *available { normal } else { faint };
            let prefix = if i + 1 == img.children.len() { "└─ " } else { "├─ " };
            out.push_str(&first.print(clr, &format!("{prefix}{platform}")));
            details(&mut out, clr, d);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}
