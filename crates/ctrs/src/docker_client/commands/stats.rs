//! `stats`: Docker's `cli/command/container/{stats,stats_helpers,
//! formatter_stats}.go`. One collector per container reads the engine's
//! stats stream; without `--no-stream` the table is redrawn every 500 ms,
//! and with no containers named, containers that start (or are created,
//! with `--all`) join and those that stop leave.

use std::io::Read;
use std::os::unix::net::UnixStream;
use std::sync::mpsc;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use serde_json::Value as Json;

use super::super::api::Api;
use super::super::api::Query;
use super::super::flags::Spec;
use super::super::log;
use super::super::format;
use super::super::ps;
use super::super::streams::OnTerminate;
use super::super::streams::Signals;
use super::super::value::Value;
use super::super::Arity;
use super::super::Cli;
use super::super::Failure;
use super::help;
use super::specs;

const FLAGS: &[Spec] = &[Spec::bool("all", Some('a')), Spec::value("format", None, "string"), Spec::bool("no-stream", None), Spec::bool("no-trunc", None)];

specs!(STATS, CONTAINER_STATS, "container", "stats", "[OPTIONS] [CONTAINER...]", help::STATS, FLAGS, Arity::AtLeast(0), true, None);

const DEFAULT_TABLE: &str = "table {{.ID}}\t{{.Name}}\t{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}\t{{.NetIO}}\t{{.BlockIO}}\t{{.PIDs}}";

pub fn stats(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_stats(cli, &STATS, args)
}

pub fn container_stats(cli: &mut Cli, args: &[String]) -> Result<(), Failure> {
    run_stats(cli, &CONTAINER_STATS, args)
}

/// One container's figures, as `StatsEntry` holds them.
#[derive(Clone, Debug, Default)]
struct Figures {
    name: String,
    id: String,
    cpu: f64,
    memory: f64,
    limit: f64,
    memory_percent: f64,
    rx: f64,
    tx: f64,
    read: f64,
    write: f64,
    pids: u64,
}

#[derive(Debug, Default)]
struct Entry {
    container: String,
    figures: Figures,
    error: Option<String>,
    invalid: bool,
}

type Shared = Arc<Mutex<Vec<Arc<Mutex<Entry>>>>>;

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The collectors' threads and the connections that end them.
#[derive(Debug, Default)]
struct Collectors {
    handles: Vec<std::thread::JoinHandle<()>>,
    sockets: Arc<Mutex<Vec<UnixStream>>>,
}

impl Collectors {
    fn stop(&mut self) {
        for s in lock(&self.sockets).iter() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

/// Adds a container unless it is there, and starts its collector; the
/// sender gets one message once the first figures or an error are in.
fn add(shared: &Shared, collectors: &mut Collectors, api: &Api, id: &str, stream: bool, first: Option<mpsc::Sender<()>>) -> bool {
    let entry = {
        let mut all = lock(shared);
        if all.iter().any(|e| lock(e).container == id) {
            return false;
        }
        let entry = Arc::new(Mutex::new(Entry { container: id.to_owned(), ..Entry::default() }));
        all.push(Arc::clone(&entry));
        entry
    };
    let mut api = api.clone();
    let sockets = Arc::clone(&collectors.sockets);
    let id = id.to_owned();
    collectors.handles.push(std::thread::spawn(move || collect(&mut api, &id, stream, &entry, first, &sockets)));
    true
}

fn remove(shared: &Shared, id: &str) {
    lock(shared).retain(|e| lock(e).container != id);
}

/// `collect`: reads the container's stats, marking it invalid after two
/// seconds without any.
fn collect(api: &mut Api, id: &str, stream: bool, entry: &Mutex<Entry>, mut first: Option<mpsc::Sender<()>>, sockets: &Mutex<Vec<UnixStream>>) {
    let done = |first: &mut Option<mpsc::Sender<()>>| {
        if let Some(tx) = first.take() {
            let _ = tx.send(());
        }
    };
    let mut query = Query::new();
    query.push("stream", if stream { "true" } else { "false" });
    let response = match api.get(&format!("/containers/{id}/stats"), &query) {
        Ok(r) => r,
        Err(e) => {
            let mut e2 = lock(entry);
            e2.error = Some(e.message().to_owned());
            e2.invalid = true;
            drop(e2);
            done(&mut first);
            return;
        }
    };
    if let Ok(s) = response.body.socket().try_clone() {
        lock(sockets).push(s);
    }
    let (tx, rx) = mpsc::sync_channel::<Result<Json, String>>(1);
    std::thread::scope(|scope| {
        scope.spawn(move || {
            let reader: Box<dyn Read + Send> = Box::new(response.body);
            for value in serde_json::Deserializer::from_reader(reader).into_iter::<Json>() {
                let end = value.is_err();
                if tx.send(value.map_err(|e| if e.is_eof() { "EOF".to_owned() } else { e.to_string() })).is_err() || end || !stream {
                    return;
                }
            }
            let _ = tx.send(Err("EOF".to_owned()));
        });
        loop {
            match rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(v)) => {
                    let mut e = lock(entry);
                    e.figures = figures(&v);
                    e.error = None;
                    e.invalid = false;
                    drop(e);
                    done(&mut first);
                    if !stream {
                        return;
                    }
                }
                Ok(Err(message)) => {
                    let mut e = lock(entry);
                    e.error = Some(message.clone());
                    e.invalid = true;
                    drop(e);
                    if message == "EOF" {
                        done(&mut first);
                        return;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let mut e = lock(entry);
                    e.figures = Figures { name: e.figures.name.clone(), id: e.figures.id.clone(), ..Figures::default() };
                    e.error = Some("timeout waiting for stats".to_owned());
                    e.invalid = true;
                    drop(e);
                    done(&mut first);
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    });
}

fn num(v: &Json, path: &[&str]) -> f64 {
    let mut cur = v;
    for key in path {
        match cur.get(key) {
            Some(next) => cur = next,
            None => return 0.0,
        }
    }
    cur.as_f64().unwrap_or(0.0)
}

/// The Linux calculations of `collect`.
fn figures(v: &Json) -> Figures {
    let cpu_delta = num(v, &["cpu_stats", "cpu_usage", "total_usage"]) - num(v, &["precpu_stats", "cpu_usage", "total_usage"]);
    let system_delta = num(v, &["cpu_stats", "system_cpu_usage"]) - num(v, &["precpu_stats", "system_cpu_usage"]);
    let mut online = num(v, &["cpu_stats", "online_cpus"]);
    if online == 0.0 {
        online = v.pointer("/cpu_stats/cpu_usage/percpu_usage").and_then(Json::as_array).map_or(0, Vec::len) as f64;
    }
    let cpu = if system_delta > 0.0 && cpu_delta > 0.0 { cpu_delta / system_delta * online * 100.0 } else { 0.0 };
    let usage = v.pointer("/memory_stats/usage").and_then(Json::as_u64).unwrap_or(0);
    let stat = |k: &str| v.pointer(&format!("/memory_stats/stats/{k}")).and_then(Json::as_u64);
    let memory = match stat("total_inactive_file") {
        Some(t) if t < usage => (usage - t) as f64,
        _ => match stat("inactive_file").unwrap_or(0) {
            i if i < usage => (usage - i) as f64,
            _ => usage as f64,
        },
    };
    let limit = num(v, &["memory_stats", "limit"]);
    let (mut rx, mut tx) = (0.0, 0.0);
    if let Some(nets) = v.get("networks").and_then(Json::as_object) {
        for n in nets.values() {
            rx += num(n, &["rx_bytes"]);
            tx += num(n, &["tx_bytes"]);
        }
    }
    let (mut read, mut write) = (0.0, 0.0);
    for e in v.pointer("/blkio_stats/io_service_bytes_recursive").and_then(Json::as_array).into_iter().flatten() {
        let op = e.get("op").and_then(Json::as_str).unwrap_or("");
        match op.as_bytes().first() {
            Some(b'r' | b'R') => read += num(e, &["value"]),
            Some(b'w' | b'W') => write += num(e, &["value"]),
            _ => {}
        }
    }
    Figures {
        name: v.get("name").and_then(Json::as_str).unwrap_or("").to_owned(),
        id: v.get("id").and_then(Json::as_str).unwrap_or("").to_owned(),
        cpu,
        memory,
        limit,
        memory_percent: if limit != 0.0 { memory / limit * 100.0 } else { 0.0 },
        rx,
        tx,
        read,
        write,
        pids: v.pointer("/pids_stats/current").and_then(Json::as_u64).unwrap_or(0),
    }
}

fn row(e: &Entry, trunc: bool) -> Value {
    let f = &e.figures;
    let dash = |text: String| Value::Str(if e.invalid { "--".to_owned() } else { text });
    let name = f.name.trim_start_matches('/');
    format::context(
        "*container.statsContext",
        vec![
            ("Container", Value::str(e.container.clone())),
            ("Name", Value::str(if name.is_empty() { "--" } else { name })),
            ("ID", Value::str(if trunc { format::truncate_id(&f.id) } else { f.id.clone() })),
            ("CPUPerc", dash(format!("{:.2}%", f.cpu))),
            ("MemUsage", Value::str(if e.invalid { "-- / --".to_owned() } else { format!("{} / {}", format::bytes_size(f.memory), format::bytes_size(f.limit)) })),
            ("MemPerc", dash(format!("{:.2}%", f.memory_percent))),
            ("NetIO", dash(format!("{} / {}", format::human_size_precision(f.rx, 3), format::human_size_precision(f.tx, 3)))),
            ("BlockIO", dash(format!("{} / {}", format::human_size_precision(f.read, 3), format::human_size_precision(f.write, 3)))),
            ("PIDs", dash(f.pids.to_string())),
        ],
        Vec::new(),
    )
}

fn render(shared: &Shared, format_text: &str, trunc: bool) -> Result<Vec<u8>, Failure> {
    let header = format::header(&[("Container", "CONTAINER"), ("Name", "NAME"), ("ID", "CONTAINER ID"), ("CPUPerc", "CPU %"), ("MemUsage", "MEM USAGE / LIMIT"), ("MemPerc", "MEM %"), ("NetIO", "NET I/O"), ("BlockIO", "BLOCK I/O"), ("PIDs", "PIDS")]);
    let rows: Vec<Value> = lock(shared).iter().map(|e| row(&lock(e), trunc)).collect();
    format::render(format_text, &header, &rows)
}

/// The line Docker logs at debug level when it starts on a container.
const COLLECTING: &str = "collecting stats for container";

fn run_stats(cli: &mut Cli, spec: &super::super::CommandSpec, args: &[String]) -> Result<(), Failure> {
    let Some(parsed) = super::super::parse_command(cli, spec, args)? else { return Ok(()) };
    let _signals = Signals::install(OnTerminate::ExitZero)?;
    let all = parsed.bool("all");
    let stream = !parsed.bool("no-stream");
    let trunc = !parsed.bool("no-trunc");
    let shared: Shared = Arc::new(Mutex::new(Vec::new()));
    let mut collectors = Collectors::default();
    let api = {
        let api = cli.api()?;
        api.ping();
        api.clone()
    };
    let show_all = parsed.args.is_empty();
    let (first_tx, first_rx) = mpsc::channel();
    let mut expected = 0usize;
    let (events_tx, events_rx) = mpsc::channel::<Result<Json, String>>();
    let mut event_thread = None;
    if show_all {
        let mut events_api = api.clone();
        let filters = vec![("type".to_owned(), vec!["container".to_owned()])];
        let mut query = Query::new();
        query.push("filters", ps::filters_json(&filters));
        let response = events_api.get("/events", &query);
        match response {
            Ok(response) => {
                if let Ok(s) = response.body.socket().try_clone() {
                    lock(&collectors.sockets).push(s);
                }
                let tx = events_tx.clone();
                event_thread = Some(std::thread::spawn(move || {
                    let reader: Box<dyn Read + Send> = Box::new(response.body);
                    for value in serde_json::Deserializer::from_reader(reader).into_iter::<Json>() {
                        let end = value.is_err();
                        if tx.send(value.map_err(|e| if e.is_eof() { "EOF".to_owned() } else { e.to_string() })).is_err() || end {
                            return;
                        }
                    }
                    let _ = tx.send(Err("EOF".to_owned()));
                }));
            }
            Err(e) => {
                let _ = events_tx.send(Err(e.message().to_owned()));
            }
        }
        let mut query = Query::new();
        if all {
            query.push("all", "1");
        }
        let body = cli.api()?.get_body("/containers/json", &query, 64 << 20)?;
        let list: Json = super::super::value::decode_serde(&body).map_err(Failure::general)?;
        for c in list.as_array().into_iter().flatten() {
            if let Some(id) = c.get("Id").and_then(Json::as_str)
                && add(&shared, &mut collectors, &api, id, stream, Some(first_tx.clone()))
            {
                log::debug(COLLECTING, &[("container", id)]);
                expected += 1;
            }
        }
    } else {
        for id in &parsed.args {
            if add(&shared, &mut collectors, &api, id, stream, Some(first_tx.clone())) {
                log::debug(COLLECTING, &[("container", id)]);
                expected += 1;
            }
        }
    }
    for _ in 0..expected {
        let _ = first_rx.recv();
    }
    if !show_all {
        let errors: Vec<String> = lock(&shared).iter().filter_map(|e| lock(e).error.clone()).collect();
        if !errors.is_empty() {
            collectors.stop();
            return super::joined(errors);
        }
    }
    let config: Json = std::fs::read(cli.config_dir.join("config.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Json::Null);
    let mut format_text = parsed.last("format").unwrap_or("").to_owned();
    if format_text.is_empty() {
        format_text = config.get("statsFormat").and_then(Json::as_str).filter(|s| !s.is_empty()).unwrap_or("table").to_owned();
    }
    if format_text == "table" {
        format_text = DEFAULT_TABLE.to_owned();
    }
    if !stream {
        let empty = lock(&shared).is_empty();
        let out = if empty { Ok(Vec::new()) } else { render(&shared, &format_text, trunc) };
        collectors.stop();
        if let Some(t) = event_thread {
            let _ = t.join();
        }
        return cli.out_bytes(&out?);
    }
    let ticker = Duration::from_millis(500);
    loop {
        let deadline = std::time::Instant::now() + ticker;
        while let Ok(event) = events_rx.recv_timeout(deadline.saturating_duration_since(std::time::Instant::now())) {
            let event = match event {
                Ok(e) => e,
                Err(message) if message == "EOF" => {
                    collectors.stop();
                    return Ok(());
                }
                Err(message) => {
                    collectors.stop();
                    return Err(Failure::general(message));
                }
            };
            let action = event.get("Action").and_then(Json::as_str).unwrap_or("");
            let id = event.pointer("/Actor/ID").and_then(Json::as_str).unwrap_or("").to_owned();
            if id.is_empty() {
                continue;
            }
            let fields = [("event", action), ("container", id.as_str())];
            if action == "start" || (all && action == "create") {
                if add(&shared, &mut collectors, &api, &id, true, None) {
                    log::debug(COLLECTING, &fields);
                }
            } else if action == "destroy" || (!all && action == "die") {
                log::debug("stop collecting stats for container", &fields);
                remove(&shared, &id);
            }
        }
        let empty = lock(&shared).is_empty();
        if empty && !show_all {
            collectors.stop();
            return cli.out("\x1b[H\x1b[J");
        }
        let rendered = render(&shared, &format_text, trunc)?;
        let mut frame = String::from("\x1b[H");
        for line in String::from_utf8_lossy(&rendered).split('\n') {
            frame.push_str(line);
            frame.push_str("\x1b[K\n");
        }
        frame.push_str("\x1b[J");
        cli.out(&frame)?;
    }
}
