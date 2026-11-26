//! zebra-bridge: connects the Zebra label printers plugged into this computer by USB to a web
//! panel. It only makes outbound HTTPS requests, so it needs no open ports, tunnel or certificate.
//!
//! It long-polls the panel for print jobs (`POST {PANEL_URL}/api/bridge/poll`), prints them and
//! posts each result back (`POST {PANEL_URL}/api/bridge/results`). Polls also carry a report of
//! the printers attached (model, resolution, readiness), which is how the panel learns they exist.
//! Every request is authenticated with `Authorization: Bearer <BRIDGE_TOKEN>`. See README.md.

mod printer;

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};
use tracing::{error, info, warn};

const CONFIG_FILE: &str = "zebra-bridge.env";
const POLL_PATH: &str = "/api/bridge/poll";
const RESULTS_PATH: &str = "/api/bridge/results";
// The panel holds a poll open for up to ~25 s waiting for jobs
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
// Re-read the printers' state this often even when the panel doesn't ask
const REPORT_EVERY: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(30);

struct Config {
    panel_url: String,
    token: String,
}

impl Config {
    fn from_env() -> Result<Config> {
        let var = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let panel_url = var("PANEL_URL").context("PANEL_URL isn't set: the address of the panel this bridge belongs to")?;
        let token = var("BRIDGE_TOKEN").context("BRIDGE_TOKEN isn't set: copy the docker run command from the panel")?;
        if !panel_url.starts_with("https://") && !panel_url.starts_with("http://") {
            bail!("PANEL_URL must start with https://");
        }
        if panel_url.starts_with("http://") {
            warn!("PANEL_URL is plain http://: the token and labels travel unencrypted");
        }
        Ok(Config { panel_url: panel_url.trim_end_matches('/').to_string(), token })
    }
}

/// Loads KEY=VALUE lines from zebra-bridge.env (next to the executable, then the working
/// directory) so it can run as a service without system environment variables. Variables
/// already set in the environment win.
fn load_config_file() {
    let candidates = [
        std::env::current_exe().ok().and_then(|exe| exe.parent().map(|dir| dir.join(CONFIG_FILE))),
        Some(PathBuf::from(CONFIG_FILE)),
    ];
    for path in candidates.into_iter().flatten() {
        let Ok(contents) = std::fs::read_to_string(&path) else { continue };
        for line in contents.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            if let Some((key, value)) = line.split_once('=') {
                let (key, value) = (key.trim(), value.trim().trim_matches('"'));
                if std::env::var_os(key).is_none() {
                    std::env::set_var(key, value);
                }
            }
        }
        return;
    }
}

/// This computer's name, shown in the panel (the docker run command passes the host's in)
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_string())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "zebra-bridge".into())
}

/// One USB conversation at a time per printer (a status query mid-print would read the wrong
/// reply), while different printers work in parallel
#[derive(Default)]
struct Locks(Mutex<HashMap<String, Arc<Mutex<()>>>>);

impl Locks {
    fn with<T>(&self, id: &str, f: impl FnOnce() -> T) -> T {
        let lock = self.0.lock().unwrap_or_else(|p| p.into_inner()).entry(id.to_string()).or_default().clone();
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        f()
    }
}

#[derive(Serialize)]
struct PrinterReport {
    #[serde(flatten)]
    info: printer::PrinterInfo,
    identity: Option<printer::Identity>,
    status: Option<printer::Status>,
    /// Its own settings when it was plugged in (or the bridge started), before any job changed them
    settings: Option<printer::Settings>,
    ready: bool,
    problems: Vec<&'static str>,
    /// Why it couldn't be opened or queried
    error: Option<String>,
}

/// Each printer's settings as first read, by id. Jobs can change them (until the printer is
/// switched off), so they're read once per connection; unplugging forgets them.
type SettingsCache = Mutex<HashMap<String, printer::Settings>>;

fn report(locks: &Locks, cache: &SettingsCache) -> Vec<PrinterReport> {
    let attached = match printer::list() {
        Ok(attached) => attached,
        Err(e) => {
            error!("couldn't list USB printers: {e:#}");
            return Vec::new();
        }
    };
    let mut cache = cache.lock().unwrap_or_else(|p| p.into_inner());
    cache.retain(|id, _| attached.iter().any(|info| &info.id == id));
    attached
        .into_iter()
        .map(|info| {
            let id = info.id.clone();
            locks.with(&id, || match printer::Printer::open(&id) {
                Ok(p) => {
                    let identity = p.identity();
                    let status = p.status();
                    let problems = status.as_ref().map(|s| s.problems()).unwrap_or_default();
                    if !cache.contains_key(&id) {
                        match p.settings() {
                            Ok(settings) => { cache.insert(id.clone(), settings); }
                            Err(e) => warn!("couldn't read {id}'s settings: {e:#}"),
                        }
                    }
                    PrinterReport {
                        ready: status.is_ok() && problems.is_empty(),
                        error: status.as_ref().err().or(identity.as_ref().err()).map(|e| format!("{e:#}")),
                        identity: identity.ok(),
                        status: status.ok(),
                        settings: cache.get(&id).cloned(),
                        problems,
                        info,
                    }
                }
                Err(e) => PrinterReport { info, identity: None, status: None, settings: None, ready: false, problems: Vec::new(), error: Some(format!("{e:#}")) },
            })
        })
        .collect()
}

#[derive(Serialize)]
struct Poll<'a> {
    hostname: &'a str,
    version: &'static str,
    /// Only sent when refreshed, to keep idle polls cheap
    printers: Option<Vec<PrinterReport>>,
}

#[derive(Deserialize)]
struct PollResponse {
    #[serde(default)]
    jobs: Vec<Job>,
    /// The panel wants fresh printer state (e.g. someone pressed Test)
    #[serde(default)]
    report: bool,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct Job {
    id: String,
    printer: String,
    zpl: String,
    #[serde(default = "yes")]
    check_ready: bool,
}

#[derive(Serialize)]
struct JobResult {
    id: String,
    ok: bool,
    /// "not_ready" (head open, no labels, paused), "not_connected", or "failed"
    code: Option<&'static str>,
    error: Option<String>,
}

fn run_job(locks: &Locks, job: &Job) -> JobResult {
    let failed = |code, error: String| JobResult { id: job.id.clone(), ok: false, code: Some(code), error: Some(error) };
    if !job.zpl.contains("^XA") || !job.zpl.contains("^XZ") {
        return failed("failed", "The job has no label format (^XA ... ^XZ)".into());
    }

    locks.with(&job.printer, || {
        let p = match printer::Printer::open(&job.printer) {
            Ok(p) => p,
            Err(e) => return failed("not_connected", format!("{e:#}")),
        };
        if job.check_ready {
            match p.status() {
                Ok(status) if !status.problems().is_empty() => return failed("not_ready", status.problems().join(". ")),
                Ok(_) => {}
                // Some connections can't report status; print anyway rather than refuse
                Err(e) => warn!("couldn't check {} before printing: {e:#}", job.printer),
            }
        }
        match p.write(job.zpl.as_bytes()) {
            Ok(()) => {
                info!(printer = job.printer, bytes = job.zpl.len(), "printed");
                JobResult { id: job.id.clone(), ok: true, code: None, error: None }
            }
            Err(e) => failed("failed", format!("{e:#}")),
        }
    })
}

fn run() -> Result<()> {
    let config = Config::from_env()?;
    let agent = ureq::AgentBuilder::new().timeout(REQUEST_TIMEOUT).build();
    let auth = format!("Bearer {}", config.token);
    let poll_url = format!("{}{POLL_PATH}", config.panel_url);
    let results_url = format!("{}{RESULTS_PATH}", config.panel_url);
    let host = hostname();
    let locks = Arc::new(Locks::default());
    let settings = SettingsCache::default();
    // Set after a job, so the panel sees the printer's state change straight away
    let report_due = Arc::new(AtomicBool::new(true));
    let mut last_report = Instant::now();
    let mut backoff = Duration::from_secs(1);
    let mut connected = false;

    info!("zebra-bridge {} ({host}) connecting to {}", env!("CARGO_PKG_VERSION"), config.panel_url);
    loop {
        let refresh = report_due.swap(false, Ordering::SeqCst) || last_report.elapsed() >= REPORT_EVERY;
        let printers = refresh.then(|| report(&locks, &settings));
        if refresh {
            last_report = Instant::now();
        }

        let response = agent
            .post(&poll_url)
            .set("Authorization", &auth)
            .send_json(Poll { hostname: &host, version: env!("CARGO_PKG_VERSION"), printers });

        let body: PollResponse = match response.map(|r| r.into_json()) {
            Ok(Ok(body)) => body,
            Ok(Err(e)) => {
                warn!("unexpected reply from the panel: {e}");
                std::thread::sleep(backoff);
                continue;
            }
            Err(ureq::Error::Status(401, _)) => {
                error!("the panel rejected BRIDGE_TOKEN: the print server was removed or its token reset. Redeploy with the panel's current docker run command");
                connected = false;
                std::thread::sleep(MAX_BACKOFF);
                continue;
            }
            Err(e) => {
                warn!("couldn't reach the panel ({e}); retrying in {}s", backoff.as_secs());
                connected = false;
                report_due.store(true, Ordering::SeqCst);
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(MAX_BACKOFF);
                continue;
            }
        };

        if !connected {
            info!("connected to the panel");
            connected = true;
        }
        backoff = Duration::from_secs(1);
        if body.report {
            report_due.store(true, Ordering::SeqCst);
        }

        // Each job on its own thread, so printers print in parallel and polling carries on
        for job in body.jobs {
            let (locks, agent, auth, url, report_due) = (locks.clone(), agent.clone(), auth.clone(), results_url.clone(), report_due.clone());
            std::thread::spawn(move || {
                let result = run_job(&locks, &job);
                if let Some(error) = &result.error {
                    warn!(printer = job.printer, "job failed: {error}");
                }
                for attempt in 0..3 {
                    match agent.post(&url).set("Authorization", &auth).send_json(&result) {
                        Ok(_) => break,
                        Err(e) if attempt < 2 => { warn!("couldn't send a job result ({e}); retrying"); std::thread::sleep(Duration::from_secs(2)) }
                        Err(e) => error!("couldn't send a job result: {e}"),
                    }
                }
                report_due.store(true, Ordering::SeqCst);
            });
        }
    }
}

fn list() -> Result<()> {
    let printers = printer::list()?;
    if printers.is_empty() {
        println!("No Zebra printers found on USB");
    }
    for p in printers {
        println!("{}  {}  (bus {}, address {})", p.id, p.product.as_deref().unwrap_or("Zebra printer"), p.bus, p.address);
    }
    Ok(())
}

/// Prints a small label with the printer's details, to check the USB connection end to end.
/// `id` can be left out when only one printer is attached.
fn test_print(id: Option<String>) -> Result<()> {
    let id = match id {
        Some(id) => id,
        None => match printer::list()?.as_slice() {
            [] => bail!("No Zebra printers found on USB"),
            [only] => only.id.clone(),
            _ => bail!("Several printers are attached; pick one: zebra-bridge test <id> (ids from `zebra-bridge list`)"),
        },
    };
    let printer = printer::Printer::open(&id)?;
    let identity = printer.identity().ok();
    match printer.status() {
        Ok(status) if !status.problems().is_empty() => bail!("{}", status.problems().join(". ")),
        Ok(_) => {}
        Err(e) => println!("Couldn't read the printer status ({e:#}); printing anyway"),
    }
    let model = identity.as_ref().map(|i| format!("{} ({} dpi)", i.model, i.dpi)).unwrap_or_else(|| "Zebra printer".into());
    printer.write(format!("^XA^CI28^FO30,30^A0N,36,36^FDzebra-bridge test^FS^FO30,80^A0N,24,24^FD{model}^FS^XZ").as_bytes())?;
    println!("Sent a test label to {model} ({id})");
    Ok(())
}

fn main() -> Result<()> {
    load_config_file();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    match std::env::args().nth(1).as_deref() {
        None | Some("run") => run(),
        Some("list") => list(),
        Some("test") => test_print(std::env::args().nth(2)),
        Some(other) => {
            eprintln!("Unknown command {other:?}\n\nUsage: zebra-bridge [run | list | test [id]]");
            std::process::exit(2);
        }
    }
}
