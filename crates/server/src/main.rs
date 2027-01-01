//! `improv-server`: a small JSON HTTP API over an Improv model store.
//!
//! The (blocking SQLite-backed) Mentat store is opened inside `spawn_blocking`
//! and never shared across tasks. The loaded model is kept in [`Older`], with
//! the store handle it came through. Each read first asks that handle whether
//! the store moved (one cheap query) and reloads when it did, so reads cost
//! one store load per write, from any writer, not per request.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
// The attribute is only used inside #[cfg(test)] modules, so non-test
// coverage builds would otherwise warn that the feature is unused.
#![cfg_attr(coverage_nightly, allow(unused_features))]

// Declarations only (the clap derive).
#[cfg_attr(coverage_nightly, coverage(off))]
mod args;

use std::collections::HashMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

use axum::{
    body::Bytes,
    extract::{
        rejection::{BytesRejection, JsonRejection},
        ConnectInfo, DefaultBodyLimit, Path, Request, State,
    },
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put, MethodRouter},
    Extension, Json, Router,
};
use improv_client::wire::WireValue;
use improv_core_model::{Coordinate, MeasureId, MeasureKind, Model, Value};
use improv_engine::dataflow::evaluate;
use improv_engine::session::{input_cell, Edit, Engine};
use improv_engine::{decode_coord, encode_coord, CoordKey};
use improv_nl_formula::{describe_formula, parse_nl_formula, NlContext};
use improv_service::authority::{cell_value, writable};
use improv_service::kept::Kept;
use improv_store::{ChangeSet, Store, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as JsonValue};

mod conn;
mod gui;
mod scheduler;
mod turn;
use scheduler::SharedStatus;
use turn::Turn;

/// What a route needs. A `Read` token may call `Read` routes, a `Write`
/// token every route; `Public` routes need no token.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope {
    Public,
    Read,
    Write,
}

/// One accepted bearer token. `name` identifies the caller in the audit log
/// and the rate limiter; the secret is never logged.
#[derive(Clone)]
pub struct Token {
    pub name: String,
    pub scope: Scope,
    pub secret: String,
}

/// Accepted bearer tokens, or open mode.
///
/// `Disabled` = no auth (local dev / tests); `Tokens` = every non-public
/// route needs `Authorization: Bearer <secret>` naming one of them (S12).
#[derive(Clone)]
pub enum Auth {
    Disabled,
    Tokens(Vec<Token>),
}

impl Auth {
    /// Build from the environment (`get` reads a variable): `IMPROV_API_TOKEN`
    /// and `IMPROV_API_TOKENS` (comma-separated) are write tokens,
    /// `IMPROV_API_TOKENS_RO` read tokens, and `IMPROV_API_TOKEN_FILE` names a
    /// file of `name:scope:secret` lines. Blank tokens are ignored; no tokens
    /// => `Disabled`. An unreadable or malformed file, or a name or secret
    /// given twice, is an error.
    fn from_lookup(get: &impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut tokens = Vec::new();
        if let Some(secret) = get("IMPROV_API_TOKEN").filter(|t| !t.trim().is_empty()) {
            tokens.push(Token {
                name: "IMPROV_API_TOKEN".into(),
                scope: Scope::Write,
                secret: secret.trim().into(),
            });
        }
        for (var, scope) in [
            ("IMPROV_API_TOKENS", Scope::Write),
            ("IMPROV_API_TOKENS_RO", Scope::Read),
        ] {
            let value = get(var).unwrap_or_default();
            let secrets = value.split(',').map(str::trim).filter(|t| !t.is_empty());
            for (i, secret) in secrets.enumerate() {
                tokens.push(Token {
                    name: format!("{var}#{}", i + 1),
                    scope,
                    secret: secret.into(),
                });
            }
        }
        if let Some(path) = get("IMPROV_API_TOKEN_FILE") {
            let err = |e: String| format!("IMPROV_API_TOKEN_FILE {path}: {e}");
            let text = std::fs::read_to_string(&path).map_err(|e| err(e.to_string()))?;
            tokens.extend(parse_token_file(&text).map_err(err)?);
            #[cfg(unix)]
            if let Ok(meta) = std::fs::metadata(&path) {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o077 != 0 {
                    eprintln!("warning: {path} is readable by other users; chmod 600 it");
                }
            }
        }
        for (i, t) in tokens.iter().enumerate() {
            if let Some(dup) = tokens[..i]
                .iter()
                .find(|u| u.name == t.name || u.secret == t.secret)
            {
                return Err(format!(
                    "tokens {} and {} repeat a name or a secret",
                    dup.name, t.name
                ));
            }
        }
        Ok(if tokens.is_empty() {
            Auth::Disabled
        } else {
            Auth::Tokens(tokens)
        })
    }
}

/// Parse a token file: one `name:scope:secret` per line, `scope` being `read`
/// or `write` (the secret may itself contain `:`); `#` comments and blank
/// lines are skipped.
fn parse_token_file(text: &str) -> Result<Vec<Token>, String> {
    let lines = text.lines().enumerate().map(|(n, l)| (n + 1, l.trim()));
    lines
        .filter(|(_, l)| !l.is_empty() && !l.starts_with('#'))
        .map(|(n, line)| {
            let mut f = line.splitn(3, ':').map(str::trim);
            let (name, scope, secret) = (f.next(), f.next(), f.next());
            let scope = match scope {
                Some("read") => Scope::Read,
                Some("write") => Scope::Write,
                _ => return Err(format!("line {n}: want name:read|write:secret")),
            };
            match (name, secret) {
                (Some(name), Some(secret)) if !name.is_empty() && !secret.is_empty() => Ok(Token {
                    name: name.into(),
                    scope,
                    secret: secret.into(),
                }),
                _ => Err(format!("line {n}: want name:read|write:secret")),
            }
        })
        .collect()
}

/// The authenticated caller, a request extension set by [`require_token`].
#[derive(Clone)]
struct Caller {
    name: String,
    scope: Scope,
}

impl Caller {
    /// Who the policies see: the token's name as the Cedar user, with no
    /// roles (a token asserts none; groups come from the model's policy
    /// document). The seam for OIDC/JWT: map the token's subject and role
    /// claims here, and nothing past it changes.
    fn principal(&self) -> improv_policy::Principal {
        improv_policy::Principal::user(self.name.clone())
    }
}

/// Request extension set by [`turn::limit`]: marking it (with the caller's
/// name) makes the request a write, which it logs with the final status.
#[derive(Clone, Default)]
struct Audited(Arc<std::sync::Mutex<Option<String>>>);

impl Audited {
    fn mark(&self, who: &str) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = Some(who.to_string());
    }

    fn who(&self) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// Request body cap (S13), default. Over-limit bodies get 413.
const MAX_BODY_BYTES: usize = 1 << 20;
/// Edits accepted per `/eval` request (S13). More gets 400.
const MAX_EDITS: usize = 10_000;
/// Whole-request deadline, including time queued for a concurrency slot (S10).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Default deadline for a client to finish sending request headers (S10).
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a stopping server waits for store work and calculations that
/// are under way.
const STOP_WAIT: Duration = Duration::from_secs(3);
/// What one connection may buffer: a request's headers, or the part of a
/// response its client has not taken yet (hyper's default is 408 KiB).
const MAX_CONN_BUFFER: usize = 64 << 10;
/// Default requests per minute per caller (token name, or client IP).
const RATE_PER_MIN: u32 = 600;
/// Callers the rate limiter tracks before it forgets idle ones.
const MAX_BUCKETS: usize = 10_000;

/// Per-caller token bucket: `per_min` requests a minute, refilled
/// continuously, all of which may come at once. `per_min == 0` disables it.
pub struct RateLimiter {
    per_min: u32,
    buckets: std::sync::Mutex<HashMap<String, (f64, tokio::time::Instant)>>,
}

impl RateLimiter {
    pub fn new(per_min: u32) -> Self {
        RateLimiter {
            per_min,
            buckets: Default::default(),
        }
    }

    /// Take one request from `key`'s bucket, or return the wait until one is free.
    fn check(&self, key: &str) -> Result<(), Duration> {
        if self.per_min == 0 {
            return Ok(());
        }
        let cap = f64::from(self.per_min);
        let per_sec = cap / 60.0;
        let now = tokio::time::Instant::now();
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        if buckets.len() >= MAX_BUCKETS && !buckets.contains_key(key) {
            // A bucket idle for a minute is full again: forgetting it is lossless.
            buckets.retain(|_, (_, t)| now - *t < Duration::from_secs(60));
            // shortcut: under a flood of distinct callers, start over; a
            // proxy-side limit is the upgrade if that matters.
            if buckets.len() >= MAX_BUCKETS {
                buckets.clear();
            }
        }
        let (tokens, last) = buckets.entry(key.to_string()).or_insert((cap, now));
        *tokens = (*tokens + (now - *last).as_secs_f64() * per_sec).min(cap);
        *last = now;
        if *tokens >= 1.0 {
            *tokens -= 1.0;
            Ok(())
        } else {
            Err(Duration::from_secs_f64((1.0 - *tokens) / per_sec))
        }
    }
}

/// Where the write audit log goes: stderr, or appended to a file. One JSON
/// object per line.
pub enum AuditLog {
    Stderr,
    File(std::sync::Mutex<std::fs::File>),
}

impl AuditLog {
    /// Append to `path`, or stderr for `None`.
    pub fn open(path: Option<&str>) -> Result<Self, String> {
        let Some(path) = path else {
            return Ok(AuditLog::Stderr);
        };
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map(|f| AuditLog::File(std::sync::Mutex::new(f)))
            .map_err(|e| format!("IMPROV_AUDIT_LOG {path}: {e}"))
    }

    fn record(&self, entry: &JsonValue) {
        let line = format!("{}\n", improv_core_model::json::sorted(entry.clone()));
        match self {
            AuditLog::Stderr => eprint!("{line}"),
            AuditLog::File(f) => {
                let mut f = f.lock().unwrap_or_else(PoisonError::into_inner);
                if let Err(e) = f.write_all(line.as_bytes()) {
                    eprint!("audit log write failed ({e}): {line}");
                }
            }
        }
    }
}

/// Read a number from the environment, or `default` when unset.
fn env_num<T: std::str::FromStr>(
    get: &impl Fn(&str) -> Option<String>,
    var: &str,
    default: T,
) -> Result<T, String> {
    match get(var) {
        None => Ok(default),
        Some(v) => v
            .trim()
            .parse()
            .map_err(|_| format!("{var}={v}: not a number")),
    }
}

pub struct AppState {
    db_path: String,
    auth: Auth,
    /// Every connection is TLS (`--tls-cert`).
    tls: bool,
    /// `None` when the scheduler is disabled (the default; `IMPROV_SCHEDULER=1` enables).
    scheduler_status: Option<SharedStatus>,
    /// Held across every load-modify-save of the store (API writes and the
    /// scheduler), so concurrent writers cannot lose each other's updates (S12).
    write_lock: tokio::sync::Mutex<()>,
    /// The model as the routes outside [`gui`] read and write it. Locked on
    /// blocking threads only.
    // shortcut: one handle serializes the checks; pool them if reads contend.
    older: std::sync::Mutex<Older>,
    /// Request body cap in bytes.
    max_body: usize,
    /// Most change streams open at once (`IMPROV_MAX_STREAMS`).
    max_streams: usize,
    /// [`REQUEST_TIMEOUT`]; tests shorten it.
    request_timeout: Duration,
    /// A slot for each request in flight ([`turn::MAX_IN_FLIGHT`]).
    in_flight: Arc<tokio::sync::Semaphore>,
    rate: RateLimiter,
    audit: AuditLog,
    /// `db_path` without credentials, for the audit log.
    model_label: String,
    /// `--static DIR`, canonical: files served at `/` beside the API.
    static_dir: Option<std::path::PathBuf>,
    /// `IMPROV_CORS_ORIGINS`: browser origins allowed to call the API from
    /// another origin. Empty (the default): no CORS headers at all.
    cors_origins: Vec<String>,
    /// The GUI routes' authority (`gui.rs`).
    gui: gui::Gui,
    /// The model's stored Cedar policies, for the routes outside
    /// [`gui`]: the same store, read the same way, but its own sessions.
    policy: improv_service::cedar::CedarPolicy,
}

/// The older routes' copy of the model, with the store it came through.
struct Older {
    kept: Kept,
    /// The copy, `None` until first read and after a failed save.
    model: Option<Held>,
    /// How many copies there have been: the next one's version.
    versions: u64,
    /// Store loads performed, so tests can check the copy is reused.
    #[cfg(test)]
    loads: u64,
}

/// One copy of the model. `version` names it, for the policies' sessions and
/// for a save: the store's own does not move with a bound table's rows.
#[derive(Clone)]
struct Held {
    model: Arc<Model>,
    version: u64,
}

impl std::ops::Deref for Held {
    type Target = Arc<Model>;
    fn deref(&self) -> &Arc<Model> {
        &self.model
    }
}

impl Older {
    fn hold(&mut self, model: Model) -> Held {
        self.versions += 1;
        let held = Held {
            model: Arc::new(model),
            version: self.versions,
        };
        self.model = Some(held.clone());
        held
    }

    /// The model now, for a request that `writes` or one that does not
    /// ([`Kept::reload`]): the copy, or a new one when the store moved (H9).
    fn current(&mut self, writes: bool) -> Result<Held, StoreError> {
        let tx = self.kept.tx();
        let model = match self.model.clone() {
            None => self.kept.load()?,
            Some(held) => match self.kept.reload(writes)? {
                // Not when all it found is our own save to a bound table: a
                // write checked against this copy would be refused.
                Some(model) if self.kept.tx() != tx || model != **held => model,
                _ => return Ok(held),
            },
        };
        #[cfg(test)]
        {
            self.loads += 1;
        }
        Ok(self.hold(model))
    }

    /// Set `cells`, which were checked against `base`, and save them alone.
    /// A conflict when `base` is no longer the copy, or the store refuses.
    fn save(
        &mut self,
        base: &Held,
        cells: &[(MeasureId, Coordinate, Option<Value>)],
    ) -> Result<Held, StoreError> {
        let held = self.model.take();
        if held.is_none_or(|h| h.version != base.version) {
            return Err(StoreError::Conflict(
                "the model was changed by another writer; reload and retry".into(),
            ));
        }
        let mut model = Model::clone(base);
        for (mid, at, value) in cells {
            let key = (*mid, at.clone());
            match value {
                Some(v) => model.inputs.insert(key, v.clone()),
                None => model.inputs.remove(&key),
            };
        }
        let changes = ChangeSet {
            cells: (cells.iter().map(|(m, at, _)| (*m, at.clone()))).collect(),
            structure: false,
        };
        self.kept.save(&model, &changes)?;
        Ok(self.hold(model))
    }
}

impl AppState {
    pub fn new(db_path: String, auth: Auth, scheduler_status: Option<SharedStatus>) -> Self {
        let policy =
            improv_service::cedar::CedarPolicy::new(&db_path, improv_policy::Channel::Server);
        AppState {
            model_label: improv_store::model_label(&db_path),
            policy,
            older: std::sync::Mutex::new(Older {
                kept: Kept::new(&db_path),
                model: None,
                versions: 0,
                #[cfg(test)]
                loads: 0,
            }),
            db_path,
            auth,
            tls: false,
            scheduler_status,
            write_lock: tokio::sync::Mutex::new(()),

            max_body: MAX_BODY_BYTES,
            max_streams: gui::MAX_STREAMS,
            request_timeout: REQUEST_TIMEOUT,
            in_flight: turn::slots(),
            rate: RateLimiter::new(RATE_PER_MIN),
            audit: AuditLog::Stderr,
            static_dir: None,
            cors_origins: Vec::new(),
            gui: gui::Gui::default(),
        }
    }

    /// Serve the files under `dir` at `/` (`--static`). Refused unless it is
    /// a readable directory.
    pub fn serve_static(&mut self, dir: &std::path::Path) -> Result<(), String> {
        let dir = dir
            .canonicalize()
            .map_err(|e| format!("--static {}: {e}", dir.display()))?;
        if !dir.is_dir() {
            return Err(format!("--static {}: not a directory", dir.display()));
        }
        self.static_dir = Some(dir);
        Ok(())
    }

    /// Apply `IMPROV_MAX_BODY_BYTES`, `IMPROV_MAX_STREAMS` (change streams
    /// open at once), `IMPROV_RATE_LIMIT` (requests a minute
    /// per caller, 0 = off), `IMPROV_AUDIT_LOG` (a file; default stderr) and
    /// `IMPROV_CORS_ORIGINS` (comma-separated origins; default none).
    pub fn configure(&mut self, get: &impl Fn(&str) -> Option<String>) -> Result<(), String> {
        self.max_body = env_num(get, "IMPROV_MAX_BODY_BYTES", MAX_BODY_BYTES)?;
        self.max_streams = env_num(get, "IMPROV_MAX_STREAMS", gui::MAX_STREAMS)?;
        self.rate = RateLimiter::new(env_num(get, "IMPROV_RATE_LIMIT", RATE_PER_MIN)?);
        self.audit = AuditLog::open(get("IMPROV_AUDIT_LOG").as_deref())?;
        self.cors_origins = cors_origins(get("IMPROV_CORS_ORIGINS").as_deref())?;
        Ok(())
    }

    /// Log one write: who, the route (`METHOD path`), the model, the status.
    fn audit_write(&self, who: &str, route: &str, status: u16) {
        self.audit.record(&json!({
            "ts": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "audit": "write",
            "who": who,
            "route": route,
            "model": self.model_label,
            "status": status,
        }));
    }
}

// Coverage exclusion: process entry point (argv, env, bind, `process::exit`);
// its parts (`Auth::from_lookup`, `configure`, `startup_check`, `serve`,
// `app`) are tested.
#[cfg_attr(coverage_nightly, coverage(off))]
fn main() {
    let rt = tokio::runtime::Runtime::new().expect("start the async runtime");
    let stores = rt.block_on(run());
    // Work on blocking threads cannot be cancelled: give it a moment.
    rt.shutdown_timeout(STOP_WAIT);
    // Closed out here, since a Postgres client panics when it is dropped
    // inside the runtime.
    drop(stores);
}

/// Serve until told to stop. Returns what holds the stores open, for
/// [`main`] to drop.
#[cfg_attr(coverage_nightly, coverage(off))]
async fn run() -> (Arc<AppState>, Option<Store>) {
    // The model (default improv.db), and the address: an argument, else
    // IMPROV_ADDR, else 127.0.0.1:3000.
    let args::Cli {
        model: db_path,
        addr,
        static_dir,
        tls_cert,
        tls_key,
    } = <args::Cli as clap::Parser>::parse();

    let get = |k: &str| std::env::var(k).ok();
    let auth = Auth::from_lookup(&get).unwrap_or_else(|e| {
        eprintln!("improv-server: {e}");
        std::process::exit(2);
    });
    if matches!(auth, Auth::Disabled) {
        eprintln!("auth disabled: set IMPROV_API_TOKEN to require a bearer token");
    }
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|e| panic!("bind {addr}: {e}"));
    let local = listener.local_addr().expect("bound socket has an address");
    // clap makes --tls-cert and --tls-key come together.
    let tls = tls_cert.zip(tls_key).map(|(cert, key)| {
        tls_acceptor(&cert, &key).unwrap_or_else(|e| {
            eprintln!("improv-server: {e}");
            std::process::exit(2);
        })
    });
    let (allow_open, allow_plain) = (get("IMPROV_ALLOW_OPEN"), get("IMPROV_ALLOW_PLAIN"));
    if let Err(e) = startup_check(
        local,
        &auth,
        tls.is_some(),
        allow_open.as_deref(),
        allow_plain.as_deref(),
    ) {
        eprintln!("improv-server: {e}");
        std::process::exit(2);
    }

    // A DuckDB file has one writing program: take it before serving, and
    // keep this handle (so the file's instance and its lock) while serving.
    let hold = hold_duckdb(&db_path).unwrap_or_else(|e| {
        eprintln!("improv-server: {e}");
        std::process::exit(2);
    });

    let scheduler_enabled =
        scheduler::scheduler_enabled(std::env::var("IMPROV_SCHEDULER").ok().as_deref());
    let tick_secs = std::env::var("IMPROV_SCHEDULER_TICK_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(5);

    let scheduler_status = scheduler_enabled.then(|| {
        Arc::new(std::sync::Mutex::new(scheduler::SchedulerStatus {
            tick_secs,
            ..Default::default()
        }))
    });
    let mut state = AppState::new(db_path, auth, scheduler_status.clone());
    state.tls = tls.is_some();
    if let Err(e) = state
        .configure(&get)
        .and_then(|()| static_dir.map_or(Ok(()), |d| state.serve_static(&d)))
    {
        eprintln!("improv-server: {e}");
        std::process::exit(2);
    }
    let limits = conn::Limits::new(
        state.max_streams,
        std::env::var("IMPROV_HEADER_TIMEOUT_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .map(Duration::from_millis)
            .unwrap_or(HEADER_READ_TIMEOUT),
    );
    let state = Arc::new(state);
    if let Some(status) = scheduler_status {
        let allow = match std::env::var("IMPROV_EXTFN_ALLOW") {
            Ok(file) => match std::fs::read_to_string(&file) {
                Ok(text) => scheduler::parse_allowlist(&text),
                Err(e) => {
                    eprintln!("scheduler: cannot read IMPROV_EXTFN_ALLOW {file}: {e}; no function will run");
                    Default::default()
                }
            },
            Err(_) => {
                eprintln!("scheduler: IMPROV_EXTFN_ALLOW unset; no function will run");
                Default::default()
            }
        };
        scheduler::spawn_scheduler(
            state.clone(),
            std::time::Duration::from_secs(tick_secs),
            status,
            Arc::new(allow),
        );
    } else {
        eprintln!("scheduler disabled (set IMPROV_SCHEDULER=1 to enable)");
    }

    // Before "listening": a supervisor may signal as soon as it sees it.
    let stop = shutdown_signal();
    let scheme = if tls.is_some() { " (TLS)" } else { "" };
    eprintln!("improv-server listening on {addr}{scheme}");
    // SIGTERM (docker stop, systemd) and Ctrl-C end the server. A request
    // in flight is cut off, after STOP_WAIT at the latest; its save is one
    // store transaction, so it lands whole or not at all.
    tokio::select! {
        () = serve(listener, app(state.clone()), limits, tls) => {}
        () = stop => eprintln!("improv-server: shutting down"),
    }
    (state, hold)
}

/// For a `duckdb:` model, open it and return the handle: while any handle
/// of this process is open, the file's one DuckDB instance stays open and
/// holds the file's lock, so no other program writes it (DuckDB allows one
/// writing program per file). Every request's store handle shares that
/// instance. A file another program holds is refused, naming it. Other
/// targets need nothing held: `None`.
pub fn hold_duckdb(target: &str) -> Result<Option<Store>, String> {
    if improv_store::duckdb_file(target).is_none() {
        return Ok(None);
    }
    Store::open(target).map(Some).map_err(|e| e.to_string())
}

/// Resolves on SIGTERM or SIGINT (Ctrl-C; Ctrl-Break on Windows). The
/// handlers are installed when this is called, not when it is first polled.
fn shutdown_signal() -> impl std::future::Future<Output = ()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).expect("install a SIGTERM handler");
        let mut int = signal(SignalKind::interrupt()).expect("install a SIGINT handler");
        async move {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
    }
    #[cfg(not(unix))]
    {
        let mut c = tokio::signal::windows::ctrl_c().expect("install a Ctrl-C handler");
        async move {
            c.recv().await;
        }
    }
}

/// Refuse, on a non-loopback address, open mode (no tokens) unless the
/// operator opts in with `IMPROV_ALLOW_OPEN=1` (S15), and tokens over plain
/// HTTP unless `IMPROV_ALLOW_PLAIN=1`: a bearer token must not cross the
/// network in cleartext. With TLS (`tls`) every connection is TLS.
pub fn startup_check(
    addr: SocketAddr,
    auth: &Auth,
    tls: bool,
    allow_open: Option<&str>,
    allow_plain: Option<&str>,
) -> Result<(), String> {
    if addr.ip().is_loopback() {
        return Ok(());
    }
    match auth {
        Auth::Disabled if allow_open != Some("1") => Err(format!(
            "refusing to serve {addr} without auth: set IMPROV_API_TOKEN, bind a \
             loopback address, or set IMPROV_ALLOW_OPEN=1"
        )),
        Auth::Tokens(_) if !tls && allow_plain != Some("1") => Err(format!(
            "refusing to serve {addr} over plain HTTP: the bearer tokens would cross the \
             network in cleartext. Give --tls-cert and --tls-key, bind a loopback address \
             behind a proxy that terminates TLS, or set IMPROV_ALLOW_PLAIN=1"
        )),
        _ => Ok(()),
    }
}

/// The TLS side of the listener: `cert` a PEM chain (the server's
/// certificate first), `key` its PEM private key. HTTP/1.1 only, over
/// ALPN, as the plain listener; rustls on the ring provider.
pub fn tls_acceptor(
    cert: &std::path::Path,
    key: &std::path::Path,
) -> Result<tokio_rustls::TlsAcceptor, String> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let at = |p: &std::path::Path, e: &dyn std::fmt::Display| format!("{}: {e}", p.display());
    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|e| at(cert, &e))?;
    if chain.is_empty() {
        return Err(at(cert, &"no certificate in it (--tls-cert wants PEM)"));
    }
    let private = PrivateKeyDer::from_pem_file(key).map_err(|e| at(key, &e))?;
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_no_client_auth()
    .with_single_cert(chain, private)
    .map_err(|e| format!("--tls-cert and --tls-key: {e}"))?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(tokio_rustls::TlsAcceptor::from(Arc::new(config)))
}

/// Accept loop: hyper HTTP/1 with a header-read timeout (S10). `axum::serve`
/// (0.7) sets no header timer, so a client that never finishes its request
/// line holds a socket forever (slow-loris). HTTP/1 only: the `hyper-util`
/// `auto` builder would pull in h2, which the API does not need. With `tls`
/// every connection is TLS; its handshake gets the header timeout too, and
/// a client that does not speak TLS is dropped.  A connection past
/// [`conn::Limits::connections`] is closed at once, unanswered.
async fn serve(
    listener: tokio::net::TcpListener,
    app: Router,
    limits: conn::Limits,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    let open = Arc::default();
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(e) => {
                // EMFILE etc.: back off instead of spinning.
                eprintln!("accept: {e}");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let Some(place) = conn::place(&open, &limits, peer.ip()) else {
            continue;
        };
        let stream = conn::Stall::new(stream, limits.write_stall);
        // The peer address keys the rate limiter for callers without a token.
        let svc = tower::ServiceExt::map_request(
            app.clone(),
            move |mut req: axum::http::Request<hyper::body::Incoming>| {
                req.extensions_mut().insert(ConnectInfo(peer));
                req
            },
        );
        let svc = hyper_util::service::TowerToHyperService::new(svc);
        let tls = tls.clone();
        tokio::spawn(async move {
            let _place = place;
            match tls {
                None => serve_connection(stream, svc, limits.header_read).await,
                Some(acceptor) => {
                    let handshake =
                        tokio::time::timeout(limits.header_read, acceptor.accept(stream));
                    if let Ok(Ok(stream)) = handshake.await {
                        serve_connection(stream, svc, limits.header_read).await;
                    }
                }
            }
        });
    }
}

async fn serve_connection<I, S>(io: I, svc: S, header_timeout: Duration)
where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    S: hyper::service::Service<
            axum::http::Request<hyper::body::Incoming>,
            Response = Response,
            Error = std::convert::Infallible,
        > + Send
        + 'static,
    S::Future: Send + 'static,
{
    use hyper_util::rt::{TokioIo, TokioTimer};
    let _ = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout)
        .max_buf_size(MAX_CONN_BUFFER)
        .serve_connection(TokioIo::new(io), svc)
        .await;
}

/// The API: method, path, the scope it needs, and the handler. Each route is
/// served at `/v1<path>` and, as an alias, at `<path>`. `docs/openapi.json`
/// documents exactly these (a test checks).
fn routes() -> Vec<(
    &'static str,
    &'static str,
    Scope,
    MethodRouter<Arc<AppState>>,
)> {
    vec![
        ("get", "/health", Scope::Public, get(health)),
        ("get", "/openapi.json", Scope::Public, get(openapi)),
        ("get", "/model", Scope::Read, get(get_model)),
        ("get", "/measures", Scope::Read, get(list_measures)),
        (
            "get",
            "/measures/{id}/values",
            Scope::Read,
            get(measure_values),
        ),
        // A what-if read; `"persist": true` needs a write token (checked in the handler).
        (
            "post",
            "/measures/{id}/eval",
            Scope::Read,
            post(eval_measure),
        ),
        ("post", "/measures/{id}/cells", Scope::Write, post(set_cell)),
        ("post", "/nl/parse", Scope::Read, post(nl_parse)),
        ("post", "/nl/describe", Scope::Read, post(nl_describe)),
        (
            "get",
            "/scheduler/status",
            Scope::Read,
            get(scheduler_status_handler),
        ),
        // What a GUI drives (gui.rs): the visible model, windows of cells,
        // edits, structure, views, undo, and the change stream.
        ("get", "/structure", Scope::Read, get(gui::structure)),
        ("get", "/capabilities", Scope::Read, get(gui::capabilities)),
        (
            "post",
            "/measures/{id}/window",
            Scope::Read,
            post(gui::window),
        ),
        ("post", "/cells", Scope::Write, post(gui::edit_cells)),
        ("post", "/measures", Scope::Write, post(gui::define)),
        (
            "put",
            "/measures/{id}",
            Scope::Write,
            put(gui::update_measure),
        ),
        (
            "delete",
            "/measures/{id}",
            Scope::Write,
            delete(gui::delete_measure),
        ),
        ("post", "/categories", Scope::Write, post(gui::add_category)),
        (
            "put",
            "/categories/{id}",
            Scope::Write,
            put(gui::rename_category),
        ),
        (
            "delete",
            "/categories/{id}",
            Scope::Write,
            delete(gui::delete_category),
        ),
        (
            "post",
            "/categories/{id}/items",
            Scope::Write,
            post(gui::add_item),
        ),
        ("put", "/items/{id}", Scope::Write, put(gui::rename_item)),
        (
            "delete",
            "/items/{id}",
            Scope::Write,
            delete(gui::delete_item),
        ),
        ("post", "/views", Scope::Write, post(gui::save_view)),
        ("put", "/views/{id}", Scope::Write, put(gui::update_view)),
        (
            "delete",
            "/views/{id}",
            Scope::Write,
            delete(gui::delete_view),
        ),
        ("post", "/undo", Scope::Write, post(gui::undo)),
        ("post", "/redo", Scope::Write, post(gui::redo)),
        ("get", "/changes", Scope::Read, get(gui::changes)),
    ]
}

/// The OpenAPI document for [`routes`].
const OPENAPI: &str = include_str!("../../../docs/openapi.json");

/// Build the router. Exposed so tests can drive it via `oneshot`.
pub fn app(state: Arc<AppState>) -> Router {
    let mut router = Router::new();
    let limits = middleware::from_fn_with_state(state.clone(), turn::limit);
    for (_, path, scope, handler) in routes() {
        let handler = match scope {
            // Answered from memory, and outside the limits: a liveness probe
            // must not fail because every slot is taken.
            Scope::Public => handler,
            _ => handler
                .route_layer(middleware::from_fn_with_state(
                    (state.clone(), scope),
                    require_token,
                ))
                .route_layer(limits.clone()),
        };
        router = router
            .route(&format!("/v1{path}"), handler.clone())
            .route(path, handler);
    }

    if state.static_dir.is_some() {
        router = router.fallback(get(static_file).layer(limits));
    }
    let router = router.layer(DefaultBodyLimit::max(state.max_body));
    // Outermost, so a preflight is answered before auth and limits.
    let router = if state.cors_origins.is_empty() {
        router
    } else {
        router.layer(middleware::from_fn_with_state(state.clone(), cors))
    };
    router.with_state(state)
}

/// `IMPROV_CORS_ORIGINS`: comma-separated origins (`https://host[:port]`),
/// matched exactly. `*` is refused: tokens ride in headers, so a wildcard
/// would let any page call the API with a visitor's token.
fn cors_origins(v: Option<&str>) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for o in v
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|o| !o.is_empty())
    {
        let o = o.trim_end_matches('/');
        let ok = (o.starts_with("http://") || o.starts_with("https://"))
            && !o["https://".len().min(o.len())..].contains('/');
        if o == "*" || !ok {
            return Err(format!(
                "IMPROV_CORS_ORIGINS: {o:?} is not an origin (https://host[:port]); \
                 \"*\" is not allowed"
            ));
        }
        out.push(o.to_owned());
    }
    Ok(out)
}

/// CORS for the origins in `IMPROV_CORS_ORIGINS` (only installed when there
/// are some). A preflight (`OPTIONS` with `Access-Control-Request-Method`)
/// from an allowed origin is answered here with 204; any other request
/// from one gets `Access-Control-Allow-Origin` on its response. Requests
/// from other origins get no CORS headers, so the browser blocks them.
async fn cors(State(state): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|o| state.cors_origins.iter().any(|a| a == o))
        .map(str::to_owned);
    let preflight = req.method() == axum::http::Method::OPTIONS
        && req
            .headers()
            .contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    let mut resp = match (&origin, preflight) {
        (Some(_), true) => {
            let mut r = StatusCode::NO_CONTENT.into_response();
            let h = r.headers_mut();
            h.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                header::HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
            );
            h.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                header::HeaderValue::from_static(
                    "authorization, content-type, x-improv-session, last-event-id",
                ),
            );
            h.insert(
                header::ACCESS_CONTROL_MAX_AGE,
                header::HeaderValue::from_static("600"),
            );
            r
        }
        _ => next.run(req).await,
    };
    let h = resp.headers_mut();
    h.append(header::VARY, header::HeaderValue::from_static("origin"));
    if let Some(o) = origin.and_then(|o| header::HeaderValue::from_str(&o).ok()) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, o);
    }
    resp
}

/// `--static`: a GET for a path the API does not route reads the file under
/// the static directory (`/` and directories are their `index.html`).
/// Paths that leave the directory (`..`, symlinks out) are 404, as are
/// missing files. Public, like `/health`: a web front end's files hold no
/// model data; the API calls it makes still need their tokens.
///
/// The file is sent a piece at a time, each read when the connection has
/// room for it, so a slow client costs a few pieces of memory and not the file.
async fn static_file(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let not_found = || (StatusCode::NOT_FOUND, "not found").into_response();
    let Some(root) = state.static_dir.clone() else {
        return not_found();
    };
    let rel = req.uri().path().trim_start_matches('/').to_owned();
    let file = tokio::task::spawn_blocking(move || {
        // Percent-encoded names are not decoded: a front end's build has
        // plain ASCII file names, and a decoded `%2e%2e` cannot sneak in.
        let mut p = root.join(&rel);
        if p.is_dir() {
            p = p.join("index.html");
        }
        let p = p.canonicalize().ok().filter(|p| p.starts_with(&root))?;
        let (piece, stamp) = read_piece(&p, 0, None).ok()?;
        Some((p, piece, stamp))
    })
    .await
    .ok()
    .flatten();
    let Some((path, first, stamp)) = file else {
        return not_found();
    };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let head = [
        (header::CONTENT_TYPE, content_type(ext).to_owned()),
        (header::CONTENT_LENGTH, stamp.0.to_string()),
    ];
    let sent = first.len() as u64;
    let rest = futures_util::stream::try_unfold((path, sent), move |(path, at)| async move {
        if at >= stamp.0 {
            return Ok(None);
        }
        let read = tokio::task::spawn_blocking(move || {
            read_piece(&path, at, Some(stamp)).map(|(piece, _)| (piece, path))
        });
        let (piece, path) = read.await.map_err(std::io::Error::other)??;
        let next = at + piece.len() as u64;
        Ok::<_, std::io::Error>(Some((piece, (path, next))))
    });
    let first = futures_util::stream::iter([Ok(first)]);
    let body = axum::body::Body::from_stream(futures_util::StreamExt::chain(first, rest));
    (head, body).into_response()
}

/// A file's length and modification time: what says it is still the same.
type Stamp = (u64, Option<std::time::SystemTime>);

/// The next piece of `path` from byte `at` (empty only for an empty file),
/// and the file's stamp.  An error when the file is no longer the one with
/// the stamp `was`: the rest of a new file must not follow the start of an
/// old one.  The file is open only for this read, since a client that reads
/// slowly would otherwise hold a second descriptor.
fn read_piece(
    path: &std::path::Path,
    at: u64,
    was: Option<Stamp>,
) -> std::io::Result<(Bytes, Stamp)> {
    use std::io::{Error, ErrorKind, Read, Seek, SeekFrom};
    const PIECE: u64 = 64 << 10;
    let mut file = std::fs::File::open(path)?;
    let meta = file.metadata()?;
    let stamp = (meta.len(), meta.modified().ok());
    if was.is_some_and(|w| w != stamp) {
        return Err(Error::other("the file changed while it was sent"));
    }
    file.seek(SeekFrom::Start(at))?;
    let mut piece = Vec::new();
    let left = stamp.0.saturating_sub(at);
    file.take(PIECE.min(left)).read_to_end(&mut piece)?;
    if piece.is_empty() && left > 0 {
        return Err(ErrorKind::UnexpectedEof.into());
    }
    Ok((piece.into(), stamp))
}

/// The content type for a file extension, for what a web build holds.
fn content_type(ext: &str) -> &'static str {
    match ext.to_ascii_lowercase().as_str() {
        "html" | "htm" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "json" | "map" => "application/json",
        "wasm" => "application/wasm",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "ico" => "image/x-icon",
        "txt" => "text/plain; charset=utf-8",
        "woff2" => "font/woff2",
        "ttf" => "font/ttf",
        _ => "application/octet-stream",
    }
}

/// Bearer-token gate for a route needing `scope`. A missing or unknown token
/// gets 401; a read token on a write route 403. The caller (the token's name,
/// or `anonymous` in open mode) is passed on as a [`Caller`] extension and
/// is rate limited; a request without a valid token is limited by client
/// address. The secret is never logged. In open mode the caller must have
/// come by an address a web page cannot forge ([`rebindable`]), else 403.
async fn require_token(
    State((state, scope)): State<(Arc<AppState>, Scope)>,
    mut req: Request,
    next: Next,
) -> Response {
    let caller = match &state.auth {
        Auth::Disabled => Ok(Caller {
            name: "anonymous".into(),
            scope: Scope::Write,
        }),
        Auth::Tokens(tokens) => req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .ok_or("missing bearer token")
            .and_then(|t| find_token(tokens, t).ok_or("invalid bearer token"))
            .map(|t| Caller {
                name: t.name.clone(),
                scope: t.scope,
            }),
    };
    let key = match (&caller, &state.auth) {
        (Ok(c), Auth::Tokens(_)) => format!("token:{}", c.name),
        _ => match req.extensions().get::<ConnectInfo<SocketAddr>>() {
            Some(ConnectInfo(a)) => format!("ip:{}", a.ip()),
            None => "ip:unknown".into(),
        },
    };
    if let Err(wait) = state.rate.check(&key) {
        let secs = wait.as_secs() + 1;
        let body = Json(json!({ "error": "rate limit exceeded" }));
        let retry = [(header::RETRY_AFTER, secs.to_string())];
        return (StatusCode::TOO_MANY_REQUESTS, retry, body).into_response();
    }
    if scope == Scope::Write {
        // Refused attempts are audited too, but not past the rate limit:
        // that is what keeps a client without a token from filling the log.
        let who = caller.as_ref().map_or("unauthenticated", |c| &c.name);
        if let Some(a) = req.extensions().get::<Audited>() {
            a.mark(who);
        }
    }
    if let (Auth::Disabled, false, Some(host)) = (&state.auth, state.tls, rebindable(&req)) {
        return ApiError::Forbidden(format!(
            "this server has no access tokens, so it answers only as localhost or an IP \
             address, not as {host}: use one of those (a proxy in front must send it as \
             Host), or give the server a token"
        ))
        .into_response();
    }
    if matches!(state.auth, Auth::Disabled) && scope == Scope::Write && cross_site(&state, &req) {
        return ApiError::Forbidden(
            "this server has no access tokens, so it takes no writes from pages of other \
             sites: list the page's origin in IMPROV_CORS_ORIGINS, or give the server a token"
                .into(),
        )
        .into_response();
    }
    let caller = match caller {
        Ok(c) => c,
        Err(msg) => {
            let challenge = [(header::WWW_AUTHENTICATE, "Bearer")];
            let body = Json(json!({ "error": msg }));
            return (StatusCode::UNAUTHORIZED, challenge, body).into_response();
        }
    };
    if scope == Scope::Write && caller.scope != Scope::Write {
        return ApiError::Forbidden("this route needs a write token".into()).into_response();
    }
    req.extensions_mut().insert(caller);
    next.run(req).await
}

/// The name a request was addressed to, when it is one a web site could have
/// pointed at this server (DNS rebinding). The browser then takes the
/// site's page and the server for one origin, and lets the page read and
/// write the model of an open server through its visitor. No site can do
/// that with `localhost` or an IP address, nor, over TLS, with a name the
/// server's certificate does not carry. A browser always sends `Host`, so a
/// request without one is not a page's.
fn rebindable(req: &Request) -> Option<&str> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    let host = req.headers().get(header::HOST)?.to_str().unwrap_or("?");
    let name = match host.rsplit_once(':') {
        Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
        _ => host,
    };
    let v6 = name.strip_prefix('[').and_then(|n| n.strip_suffix(']'));
    let safe = v6.is_some_and(|n| n.parse::<Ipv6Addr>().is_ok())
        || name.parse::<Ipv4Addr>().is_ok()
        || name.eq_ignore_ascii_case("localhost")
        || name.to_ascii_lowercase().ends_with(".localhost");
    (!safe).then_some(host)
}

/// Whether a page of another site sent this, by the browser's own word, and
/// not one of `IMPROV_CORS_ORIGINS`. A browser asks first (a preflight)
/// before such a page may send JSON, but not for a POST without a body,
/// as `/undo` is.
fn cross_site(state: &AppState, req: &Request) -> bool {
    let is = |name: &str, v: &str| req.headers().get(name).is_some_and(|h| h == v);
    is("sec-fetch-site", "cross-site") && !state.cors_origins.iter().any(|o| is("origin", o))
}

/// The token whose secret is `presented`. Constant-time (S15): every token is
/// compared, and each comparison folds over all bytes, so timing reveals
/// neither which token matched nor the length of a matching prefix.
fn find_token<'a>(tokens: &'a [Token], presented: &str) -> Option<&'a Token> {
    tokens.iter().fold(None, |hit, t| {
        match ct_eq(t.secret.as_bytes(), presented.as_bytes()) {
            true => Some(t),
            false => hit,
        }
    })
}

/// Byte-wise xor accumulate; no early exit on the first differing byte.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    let diff = a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y));
    (a.len() == b.len()) & (diff == 0)
}

// --- error handling: never panic on request input ---

impl From<JsonRejection> for ApiError {
    fn from(e: JsonRejection) -> Self {
        // Keep the v1 contract (any bad body -> 400) except an oversized one.
        let status = match e.status() {
            StatusCode::PAYLOAD_TOO_LARGE => StatusCode::PAYLOAD_TOO_LARGE,
            _ => StatusCode::BAD_REQUEST,
        };
        ApiError::Rejected(status, e.body_text())
    }
}

enum ApiError {
    /// A rejected JSON body (malformed -> 400, oversized -> 413).
    Rejected(StatusCode, String),
    BadRequest(String),
    Forbidden(String),
    NotFound(String),
    /// The store changed under the cached model (another process wrote).
    Conflict(String),
    Internal(String),
}

/// Id logged with each internal error and echoed to the client as `request_id`.
static NEXT_ERROR_ID: AtomicU64 = AtomicU64::new(1);

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, msg) = match self {
            ApiError::Rejected(s, m) => (s, m),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m),
            ApiError::Forbidden(m) => (StatusCode::FORBIDDEN, m),
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m),
            ApiError::Internal(detail) => {
                // The detail (store/SQLite errors carry the DB path) stays in
                // the server log; the client gets an id to quote (S14).
                let id = NEXT_ERROR_ID.fetch_add(1, Ordering::Relaxed);
                eprintln!("request {id}: internal error: {detail}");
                let body = json!({ "error": "internal error", "request_id": id });
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(body)).into_response();
            }
        };
        (status, Json(json!({ "error": msg }))).into_response()
    }
}

/// Run `f` on the older routes' copy of the model, on a blocking thread.
async fn older(
    state: &Arc<AppState>,
    f: impl FnOnce(&mut Older) -> Result<Held, StoreError> + Send + 'static,
) -> Result<Held, ApiError> {
    let st = state.clone();
    tokio::task::spawn_blocking(move || {
        f(&mut st.older.lock().unwrap_or_else(PoisonError::into_inner))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("task join: {e}")))?
    .map_err(|e| match e {
        StoreError::Conflict(_) => ApiError::Conflict(e.to_string()),
        StoreError::Refused(m) => ApiError::BadRequest(m),
        e => ApiError::Internal(e.to_string()),
    })
}

/// The current model, for a request that only reads: [`Older::current`].
async fn load_model(state: &Arc<AppState>) -> Result<Held, ApiError> {
    older(state, |o| o.current(false)).await
}

/// Set and save cells checked against `base`: [`Older::save`]. Call with
/// `write_lock` held.
async fn save_cells(
    state: &Arc<AppState>,
    base: Held,
    cells: Vec<(MeasureId, Coordinate, Option<Value>)>,
) -> Result<Held, ApiError> {
    older(state, move |o| o.save(&base, &cells)).await
}

/// The caller's decisions over `model` (what [`load_model`] returned), and
/// refuse the request outright when the policies do not let it open the
/// model. Sessions are keyed by the copy's version, so a structure change
/// (any load or save) makes new ones. In `spawn_blocking`: the policy reads
/// the store, and a blocking `postgres::Client` must not run on the async
/// runtime.
async fn access(
    state: &Arc<AppState>,
    model: &Held,
    caller: &Caller,
) -> Result<Arc<dyn improv_service::policy::Access>, ApiError> {
    let (state, model, who) = (state.clone(), model.clone(), caller.principal());
    tokio::task::spawn_blocking(move || {
        use improv_service::policy::Policy;
        let access = state.policy.session(&model, model.version, &who);
        let gate = improv_service::policy::Gate {
            access: &*access,
            model: &model,
        };
        if !gate.sees_model() {
            return Err(ApiError::Forbidden("not allowed".into()));
        }
        Ok(access)
    })
    .await
    .map_err(|e| ApiError::Internal(e.to_string()))?
}

/// The gate over `model` for `access`.
fn gate<'a>(
    access: &'a Arc<dyn improv_service::policy::Access>,
    model: &'a Model,
) -> improv_service::policy::Gate<'a> {
    improv_service::policy::Gate {
        access: &**access,
        model,
    }
}

/// A write (or a what-if edit) of measure `mid` at `coord`, checked
/// against the policies before [`validate_write`]: a cell the caller may
/// not see or edit is refused with `missing`, what the route answers for
/// a measure that does not exist, so a refusal reveals nothing. `edit`
/// false (a what-if) needs the cell visible only.
fn check_cell(
    g: &improv_service::policy::Gate,
    mid: MeasureId,
    coord: &Coordinate,
    edit: bool,
    missing: fn(String) -> ApiError,
) -> Result<(), ApiError> {
    let shown = g.sees_measure(mid) && g.sees_cell(mid, coord);
    // An edit's derived-or-filled refusal is validate_write's, after this.
    let input = g.model.measures.get(&mid).is_some_and(|m| m.is_input());
    if !shown || (edit && input && !g.edits_cell(mid, coord)) {
        return Err(missing(format!("no measure {}", mid.0)));
    }
    Ok(())
}

/// S12: a write must target an existing input measure (one no refresh
/// fills, unless `edit` is false: a what-if), at a coordinate naming
/// exactly the measure's categories, each with an item of that category, and
/// carry a value of its type (`None` clears the cell). Returns that value.
fn validate_write(
    model: &Model,
    mid: MeasureId,
    coord: &Coordinate,
    value: Option<f64>,
    edit: bool,
) -> Result<Option<Value>, ApiError> {
    let bad = |m: String| Err(ApiError::BadRequest(m));
    let Some(measure) = model.measures.get(&mid) else {
        return bad(format!("no measure {}", mid.0));
    };
    if edit || !measure.is_input() {
        writable(model, measure).map_err(ApiError::BadRequest)?;
    }
    let value =
        cell_value(measure, value.map(WireValue::Number).as_ref()).map_err(ApiError::BadRequest)?;
    let dims_ok = coord.dims.len() == measure.categories.len()
        && measure.categories.iter().all(|c| {
            coord
                .dims
                .get(c)
                .and_then(|i| model.items.get(i))
                .is_some_and(|item| item.category == *c)
        });
    if !dims_ok {
        return bad(format!(
            "coordinate must name one item for each category of measure {}",
            mid.0
        ));
    }
    Ok(value)
}

// --- handlers ---

async fn health() -> &'static str {
    "ok"
}

async fn openapi() -> Response {
    ([(header::CONTENT_TYPE, "application/json")], OPENAPI).into_response()
}

/// Scheduler observability: enabled/tick/last-refreshed. Protected (not a
/// liveness probe like `/health`) since it can reveal which measures exist.
async fn scheduler_status_handler(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<JsonValue>, ApiError> {
    let Some(status) = &state.scheduler_status else {
        return Ok(Json(json!({ "enabled": false })));
    };
    // An unreadable store is what a failing tick reports: say that, with
    // no measure named (the policies cannot be read either).
    let Ok(model) = load_model(&state).await else {
        let s = status.lock().unwrap_or_else(PoisonError::into_inner);
        return Ok(Json(json!({
            "enabled": true,
            "last_error": "the model store cannot be read",
            "last_tick_refreshed": [],
            "tick_secs": s.tick_secs,
        })));
    };
    let access = access(&state, &model, &caller).await?;
    let g = gate(&access, &model);
    let s = status.lock().unwrap_or_else(PoisonError::into_inner);
    // A hidden measure's id, or an error that may name one, is not shown.
    let refreshed: Vec<u32> = (s.last_tick_refreshed.iter().copied())
        .filter(|m| g.sees_measure(MeasureId(*m)))
        .collect();
    let error = (s.last_error.clone()).map(|e| match access.restricted() {
        true => "a refresh failed; the server's log says why".to_string(),
        false => e,
    });
    Ok(Json(improv_core_model::json::sorted(json!({
        "enabled": true,
        "tick_secs": s.tick_secs,
        "last_tick_refreshed": refreshed,
        "last_error": error,
    }))))
}

/// The whole stored model, unfiltered: refused for a model with access
/// policies (403, as for a model the caller may not open), whoever asks.
async fn get_model(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> Result<Response, ApiError> {
    let model = load_model(&state).await?;
    if access(&state, &model, &caller).await?.restricted() {
        return Err(ApiError::Forbidden(
            "this model has access policies: read it through /v1/structure and the measure routes"
                .into(),
        ));
    }
    Ok(Json(&**model).into_response())
}

#[derive(Serialize)]
struct MeasureSummary {
    id: u32,
    name: String,
    kind: &'static str,
    categories: Vec<String>,
}

async fn list_measures(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
) -> Result<Json<Vec<MeasureSummary>>, ApiError> {
    let model = load_model(&state).await?;
    let access = access(&state, &model, &caller).await?;
    let g = gate(&access, &model);
    let mut out: Vec<MeasureSummary> = model
        .measures
        .values()
        .filter(|m| g.sees_measure(m.id))
        .map(|m| MeasureSummary {
            id: m.id.0,
            name: m.name.0.clone(),
            kind: if m.is_input() { "input" } else { "derived" },
            categories: m
                .categories
                .iter()
                .map(|c| category_name(&model, *c))
                .collect(),
        })
        .collect();
    out.sort_by_key(|m| m.id);
    Ok(Json(out))
}

#[derive(Serialize)]
struct Cell {
    coord: Vec<[String; 2]>,
    value: f64,
}

async fn measure_values(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Path(id): Path<u32>,
) -> Result<Json<Vec<Cell>>, ApiError> {
    let model = load_model(&state).await?;
    let access = access(&state, &model, &caller).await?;
    let g = gate(&access, &model);
    let mid = MeasureId(id);
    // A hidden measure answers exactly as a missing one.
    let measure = model
        .measures
        .get(&mid)
        .filter(|_| g.sees_measure(mid))
        .ok_or_else(|| ApiError::NotFound(format!("no measure {id}")))?;

    let cells = match &measure.kind {
        MeasureKind::Input => model
            .inputs
            .iter()
            .filter(|((m, coord), _)| *m == mid && g.sees_cell(mid, coord))
            .filter_map(|((_, coord), val)| {
                val.as_number().map(|n| readable_cell(&model, coord, n))
            })
            .collect(),
        // Computed over every cell, then filtered: totals are the model's.
        MeasureKind::Derived(_) => {
            let mut out =
                evaluate(&model, &[mid]).map_err(|e| ApiError::Internal(e.to_string()))?;
            let values = out.remove(&mid).unwrap_or_default();
            values
                .into_iter()
                .filter(|(k, _)| g.sees_cell(mid, &decode_coord(k)))
                .map(|(k, n)| readable_key(&model, &k, n.as_num().unwrap_or(f64::NAN)))
                .collect()
        }
    };
    Ok(Json(cells))
}

/// One edit in an `/eval` request: `measure` id, `coord` as `[[cat_id, item_id], ...]`
/// (numeric ids, matching `CoordKey`), and `value` (`null` clears the cell).
#[derive(Deserialize)]
struct EvalEdit {
    measure: u32,
    coord: CoordKey,
    value: Option<f64>,
}

#[derive(Deserialize)]
struct EvalReq {
    #[serde(default)]
    edits: Vec<EvalEdit>,
    #[serde(default)]
    persist: bool,
}

/// Incremental / what-if evaluation. Builds a short-lived live `Engine` over
/// all derived measures, applies the batch of edits as deltas, and returns the
/// recomputed snapshot for measure `{id}` as `[{coord: [[cat_name,item_name]..], value}]`.
///
/// Stateless by design: the `Engine` owns a worker thread and a live dataflow
/// and is not cheaply shareable across async tasks, so v1 rebuilds one per
/// request inside `spawn_blocking`. A persistent per-session engine pool is a
/// later optimization. Edits are pure what-if unless `"persist": true`, in
/// which case each edit is also written to the model store.
async fn eval_measure(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Extension(audited): Extension<Audited>,
    Extension(turn): Extension<Turn>,
    Path(id): Path<u32>,
    body: Result<Json<EvalReq>, JsonRejection>,
) -> Result<Json<Vec<Cell>>, ApiError> {
    let Json(req) = body?;
    if req.persist {
        audited.mark(&caller.name);
        if caller.scope != Scope::Write {
            return Err(ApiError::Forbidden("a read token cannot persist".into()));
        }
    }
    if req.edits.len() > MAX_EDITS {
        return Err(ApiError::BadRequest(format!(
            "too many edits ({}); at most {MAX_EDITS} per request",
            req.edits.len()
        )));
    }
    let mid = MeasureId(id);

    let write = match req.persist {
        true => Some(turn.write(&state).await?),
        false => None,
    };
    let persist = req.persist;
    let mut model = older(&state, move |o| o.current(persist)).await?;
    let access = access(&state, &model, &caller).await?;
    let measure = model
        .measures
        .get(&mid)
        .filter(|_| gate(&access, &model).sees_measure(mid))
        .ok_or_else(|| ApiError::NotFound(format!("no measure {id}")))?;
    if measure.is_input() {
        return Err(ApiError::BadRequest(format!(
            "measure {id} is an input; use /eval on a derived measure"
        )));
    }

    // Validate every edit, what-if ones too: the engine never sees junk.
    let cells = req
        .edits
        .iter()
        .map(|e| {
            let coord = decode_coord(&e.coord);
            if coord.dims.len() != e.coord.len() {
                return Err(ApiError::BadRequest("coordinate repeats a category".into()));
            }
            check_cell(
                &gate(&access, &model),
                MeasureId(e.measure),
                &coord,
                req.persist,
                ApiError::BadRequest,
            )?;
            let mid = MeasureId(e.measure);
            let value = validate_write(&model, mid, &coord, e.value, req.persist)?;
            Ok((mid, coord, value))
        })
        .collect::<Result<Vec<_>, ApiError>>()?;

    // Persist first (so a persisted edit is durable even if the caller only
    // wants the side effect); the engine below then sees the same values.
    if req.persist {
        model = save_cells(&state, model, cells.clone()).await?;
    }
    drop(write);

    // All derived measures are the engine's targets.
    let targets: Vec<MeasureId> = model
        .measures
        .iter()
        .filter(|(_, m)| !m.is_input())
        .map(|(id, _)| *id)
        .collect();
    let edits: Vec<Edit> = cells
        .iter()
        .map(|(mid, coord, value)| Edit {
            measure: *mid,
            coord: encode_coord(coord),
            value: value
                .as_ref()
                .and_then(|v| input_cell(model.measures[mid].value_type, v)),
        })
        .collect();

    // Engine owns a worker thread and holds a live dataflow: do it all on a
    // blocking thread and never across an await point.
    let engine_model = model.clone();
    let values = tokio::task::spawn_blocking(move || {
        let (mut engine, _initial) =
            Engine::new(&engine_model, &targets).map_err(|e| e.to_string())?;
        let snap = engine.apply(edits).map_err(|e| e.to_string())?;
        Ok::<_, String>(snap.get(&mid).cloned().unwrap_or_default())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("task join: {e}")))?
    .map_err(ApiError::Internal)?;

    // The model the edits were checked against; after a persist, the saved
    // one has the same structure.
    let g = gate(&access, &model);
    let cells = values
        .iter()
        .filter(|(k, _)| g.sees_cell(mid, &decode_coord(k)))
        .map(|(k, n)| readable_key(&model, k, n.as_num().unwrap_or(f64::NAN)))
        .collect();
    Ok(Json(cells))
}

#[derive(Deserialize)]
struct NlParseReq {
    text: String,
}

/// `model` with only the measures `access` shows, for routes that resolve
/// or print names (the NL routes): a hidden measure is then unknown, as
/// one that does not exist. Categories are all shown (ViewModel).
fn visible_names(
    model: &Arc<Model>,
    access: &Arc<dyn improv_service::policy::Access>,
) -> Arc<Model> {
    if !access.restricted() {
        return model.clone();
    }
    let g = gate(access, model);
    let mut m = Model::new();
    for c in model.categories.values() {
        m.add_category(c.id, c.name.0.clone());
    }
    for x in model.measures.values().filter(|x| g.sees_measure(x.id)) {
        m.add_measure(x.clone());
    }
    Arc::new(m)
}

async fn nl_parse(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    body: Result<Json<NlParseReq>, JsonRejection>,
) -> Result<Json<JsonValue>, ApiError> {
    let Json(req) = body?;
    let model = load_model(&state).await?;
    let model = visible_names(&model, &access(&state, &model, &caller).await?);
    let ctx = NlContext::new(&model);
    match parse_nl_formula(&ctx, &req.text) {
        Ok(formula) => Ok(Json(improv_core_model::json::sorted(
            serde_json::to_value(&formula).map_err(|e| ApiError::Internal(e.to_string()))?,
        ))),
        Err(e) => Err(ApiError::BadRequest(e.to_string())),
    }
}

#[derive(Deserialize)]
struct NlDescribeReq {
    formula: improv_core_model::Formula,
}

async fn nl_describe(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    body: Result<Bytes, BytesRejection>,
) -> Result<Json<JsonValue>, ApiError> {
    let body = body.map_err(|e| ApiError::Rejected(e.status(), e.body_text()))?;
    // Not `Json`: a formula at the depth limit is past serde_json's 128 levels.
    let req: NlDescribeReq = improv_core_model::json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("invalid formula: {e}")))?;
    let model = load_model(&state).await?;
    let model = visible_names(&model, &access(&state, &model, &caller).await?);
    let ctx = NlContext::new(&model);
    Ok(Json(
        json!({ "text": describe_formula(&ctx, &req.formula) }),
    ))
}

#[derive(Deserialize)]
struct SetCellReq {
    coord: Coordinate,
    value: f64,
}

async fn set_cell(
    State(state): State<Arc<AppState>>,
    Extension(caller): Extension<Caller>,
    Extension(turn): Extension<Turn>,
    Path(id): Path<u32>,
    body: Result<Json<SetCellReq>, JsonRejection>,
) -> Result<Json<JsonValue>, ApiError> {
    let Json(req) = body?;
    let mid = MeasureId(id);

    let _write = turn.write(&state).await?;
    let model = older(&state, |o| o.current(true)).await?;
    let access = access(&state, &model, &caller).await?;
    let g = gate(&access, &model);
    if !g.sees_measure(mid) {
        return Err(ApiError::NotFound(format!("no measure {id}")));
    }
    // A coordinate that does not fit is validate_write's 400; one that fits
    // but the caller may not edit answers as a measure that does not exist.
    let value = validate_write(&model, mid, &req.coord, Some(req.value), true);
    if value.is_ok() {
        check_cell(&g, mid, &req.coord, true, ApiError::NotFound)?;
    }
    save_cells(&state, model.clone(), vec![(mid, req.coord, value?)]).await?;

    Ok(Json(json!({ "ok": true })))
}

// --- coordinate rendering helpers ---

fn category_name(model: &Model, c: improv_core_model::CategoryId) -> String {
    model
        .categories
        .get(&c)
        .map(|cat| cat.name.0.clone())
        .unwrap_or_else(|| format!("category {}", c.0))
}

/// Render a coordinate as `[[category_name, item_name], ...]`, sorted by
/// category id for stability.
fn readable_cell(model: &Model, coord: &Coordinate, value: f64) -> Cell {
    let mut pairs: Vec<[String; 2]> = coord
        .dims
        .iter()
        .map(|(cat, item)| {
            let cat_name = category_name(model, *cat);
            let item_name = model
                .items
                .get(item)
                .map(|i| i.name.0.clone())
                .unwrap_or_else(|| format!("item {}", item.0));
            [cat_name, item_name]
        })
        .collect();
    pairs.sort();
    Cell {
        coord: pairs,
        value,
    }
}

fn readable_key(model: &Model, key: &CoordKey, value: f64) -> Cell {
    readable_cell(model, &decode_coord(key), value)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
pub(crate) mod tests {
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::{Request, StatusCode};
    use improv_core_model::{
        BinaryOp, DimensionSpec, Expr, ItemId, Measure, MeasureKind, Name, ValueType,
    };
    use improv_core_model::{CategoryId, Coordinate};
    use tower::util::ServiceExt; // for `oneshot`

    // Canonical Time x Product revenue model, matching the engine's fixture.
    pub(crate) fn revenue_model() -> Model {
        let mut m = Model::new();
        let (time, product) = (CategoryId(1), CategoryId(2));
        m.add_category(time, "Time");
        m.add_category(product, "Product");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(11), time, "2026");
        m.add_item(ItemId(20), product, "WidgetA");
        m.add_item(ItemId(21), product, "WidgetB");

        m.add_measure(Measure {
            id: MeasureId(100),
            name: Name("Price".into()),
            value_type: ValueType::Number,
            categories: vec![product],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(101),
            name: Name("Quantity".into()),
            value_type: ValueType::Number,
            categories: vec![time, product],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(102),
            name: Name("Revenue".into()),
            value_type: ValueType::Number,
            categories: vec![time, product],
            kind: MeasureKind::Derived(improv_core_model::Formula::new(Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(Expr::Ref(MeasureId(100), DimensionSpec::default())),
                Box::new(Expr::Ref(MeasureId(101), DimensionSpec::default())),
            ))),
            description: None,
            format: None,
        });

        let coord = |pairs: &[(CategoryId, ItemId)]| Coordinate::from_pairs(pairs.iter().copied());
        m.set_input(
            MeasureId(100),
            coord(&[(product, ItemId(20))]),
            Value::Number(10.0),
        );
        m.set_input(
            MeasureId(100),
            coord(&[(product, ItemId(21))]),
            Value::Number(20.0),
        );
        m.set_input(
            MeasureId(101),
            coord(&[(time, ItemId(10)), (product, ItemId(20))]),
            Value::Number(100.0),
        );
        m.set_input(
            MeasureId(101),
            coord(&[(time, ItemId(10)), (product, ItemId(21))]),
            Value::Number(50.0),
        );
        m.set_input(
            MeasureId(101),
            coord(&[(time, ItemId(11)), (product, ItemId(20))]),
            Value::Number(120.0),
        );
        m.set_input(
            MeasureId(101),
            coord(&[(time, ItemId(11)), (product, ItemId(21))]),
            Value::Number(80.0),
        );
        m
    }

    /// A fresh path in this process's temp dir. A counter, not the clock:
    /// parallel tests could read the same nanosecond.
    pub(crate) fn temp_path(tag: &str) -> std::path::PathBuf {
        static N: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!("improv-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{tag}-{}", N.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_file(&path);
        path
    }

    /// The binary's connection limits, with this header timeout.
    pub(crate) fn limits(header_read: Duration) -> conn::Limits {
        conn::Limits::new(gui::MAX_STREAMS, header_read)
    }

    // Seed a fresh on-disk store in a temp dir and return the router + path.
    pub(crate) fn seeded_app() -> (Router, std::path::PathBuf) {
        let path = temp_path("model.db");
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        store.save_model(&revenue_model()).unwrap();
        let state = Arc::new(AppState::new(
            path.to_str().unwrap().to_string(),
            Auth::Disabled,
            None,
        ));
        (app(state), path)
    }

    fn token(name: &str, scope: Scope, secret: &str) -> Token {
        Token {
            name: name.into(),
            scope,
            secret: secret.into(),
        }
    }

    // Same seeded store, but auth enabled with a single write token.
    fn authed_app(secret: &str) -> (Router, std::path::PathBuf) {
        let (_, path) = seeded_app();
        let state = Arc::new(AppState::new(
            path.to_str().unwrap().to_string(),
            Auth::Tokens(vec![token("t", Scope::Write, secret)]),
            None,
        ));
        (app(state), path)
    }

    /// A seeded store with a write token `w` (secret `ws`) and a read token
    /// `r` (secret `rs`), state settings from `env`.
    fn scoped_state(env: &[(&str, &str)]) -> Arc<AppState> {
        let (_, path) = seeded_app();
        let auth = Auth::Tokens(vec![
            token("w", Scope::Write, "wsecret-9f3c"),
            token("r", Scope::Read, "rsecret-7a1d"),
        ]);
        let mut state = AppState::new(path.to_str().unwrap().into(), auth, None);
        state.configure(&lookup(env)).unwrap();
        Arc::new(state)
    }

    /// An environment lookup over fixed pairs (tests never touch the real one).
    fn lookup<'a>(env: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| {
            env.iter()
                .find(|(n, _)| *n == k)
                .map(|(_, v)| v.to_string())
        }
    }

    fn get_with_bearer(uri: &str, token: Option<&str>) -> Request<Body> {
        let mut b = Request::get(uri);
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        b.body(Body::empty()).unwrap()
    }

    pub(crate) async fn body_json(resp: Response) -> JsonValue {
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    // -- the web front end's needs (I1): static files and CORS

    /// An app over the seeded model with `state` adjusted by `f`.
    fn app_with(f: impl FnOnce(&mut AppState)) -> (Router, std::path::PathBuf) {
        let path = temp_path("model.db");
        Store::open(path.to_str().unwrap())
            .unwrap()
            .save_model(&revenue_model())
            .unwrap();
        let mut state = AppState::new(
            path.to_str().unwrap().to_string(),
            Auth::Tokens(vec![token("w", Scope::Write, "s3cret")]),
            None,
        );
        f(&mut state);
        (app(Arc::new(state)), path)
    }

    async fn body_bytes(resp: Response) -> Vec<u8> {
        to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    /// A file goes out in pieces, not read whole for each request; one that
    /// changes under a slow client ends the response, not mixes two files.
    #[tokio::test]
    async fn static_files_are_sent_in_pieces() {
        use futures_util::StreamExt;
        let dir = temp_path("web");
        std::fs::create_dir_all(&dir).unwrap();
        let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("app.wasm"), &big).unwrap();
        std::fs::write(dir.join("empty.txt"), "").unwrap();
        let (app, _p) = app_with(|s| s.serve_static(&dir).unwrap());
        let get = |uri: &str| {
            app.clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        };
        let r = get("/app.wasm").await.unwrap();
        assert_eq!(r.headers()[header::CONTENT_LENGTH], "300000");
        let mut pieces = r.into_body().into_data_stream();
        let mut got = Vec::new();
        while let Some(piece) = pieces.next().await {
            let piece = piece.unwrap();
            assert!(piece.len() <= 64 << 10, "{} bytes at once", piece.len());
            got.extend_from_slice(&piece);
        }
        assert!(got == big, "the pieces are not the file");
        let r = get("/empty.txt").await.unwrap();
        assert_eq!(r.headers()[header::CONTENT_LENGTH], "0");
        assert!(body_bytes(r).await.is_empty());

        let mut pieces = get("/app.wasm")
            .await
            .unwrap()
            .into_body()
            .into_data_stream();
        assert!(pieces.next().await.unwrap().is_ok());
        std::fs::write(dir.join("app.wasm"), &big[1..]).unwrap();
        assert!(pieces.next().await.unwrap().is_err());
    }

    /// `--static DIR` serves its files (index.html for `/` and a directory)
    /// with their types, public, beside the API; nothing outside DIR, and
    /// without the flag nothing at all.
    #[tokio::test]
    async fn static_files_are_served_beside_the_api() {
        let dir = temp_path("web");
        std::fs::create_dir_all(dir.join("pkg")).unwrap();
        std::fs::write(dir.join("index.html"), "<p>improv</p>").unwrap();
        std::fs::write(dir.join("pkg/app.wasm"), b"\0asm").unwrap();
        std::fs::write(dir.join("pkg/index.html"), "pkg").unwrap();
        let outside = temp_path("secret.txt");
        std::fs::write(&outside, "no").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, dir.join("link.txt")).unwrap();
        let (app, _p) = app_with(|s| s.serve_static(&dir).unwrap());
        let get = |uri: &str| {
            app.clone()
                .oneshot(Request::get(uri).body(Body::empty()).unwrap())
        };

        let r = get("/").await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/html; charset=utf-8"
        );
        assert_eq!(body_bytes(r).await, b"<p>improv</p>");
        let r = get("/pkg/app.wasm").await.unwrap();
        assert_eq!(r.headers()[header::CONTENT_TYPE], "application/wasm");
        assert_eq!(body_bytes(r).await, b"\0asm");
        assert_eq!(body_bytes(get("/pkg/").await.unwrap()).await, b"pkg");
        for bad in [
            "/nope.js",
            "/../secret.txt",
            "/pkg/../../secret.txt",
            "/link.txt",
        ] {
            let r = get(bad).await.unwrap();
            assert_eq!(r.status(), StatusCode::NOT_FOUND, "{bad}");
        }
        // The API still routes, and still wants its token.
        assert_eq!(get("/health").await.unwrap().status(), StatusCode::OK);
        assert_eq!(
            get("/v1/measures").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        // No flag: no files.
        let (plain, _p) = app_with(|_| ());
        let r = plain
            .oneshot(Request::get("/").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        // A bad directory is refused at startup.
        let mut s = AppState::new(String::new(), Auth::Disabled, None);
        assert!(s
            .serve_static(&outside)
            .unwrap_err()
            .contains("not a directory"));
        assert!(s.serve_static(&dir.join("missing")).is_err());
        assert_eq!(content_type("CSS"), "text/css; charset=utf-8");
        assert_eq!(content_type("bin"), "application/octet-stream");
        let _ = std::fs::remove_file(&outside);
    }

    /// CORS is off by default (no headers); with IMPROV_CORS_ORIGINS an
    /// allowed origin's preflight is answered and its responses carry
    /// Access-Control-Allow-Origin, and any other origin gets nothing.
    #[tokio::test]
    async fn cors_is_off_by_default_and_exact_when_configured() {
        let from = |origin: &str, method: &str, preflight: bool| {
            let mut b = Request::builder()
                .method(method)
                .uri("/v1/measures")
                .header(header::ORIGIN, origin);
            if preflight {
                b = b
                    .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
                    .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "authorization");
            } else {
                b = b.header(header::AUTHORIZATION, "Bearer s3cret");
            }
            b.body(Body::empty()).unwrap()
        };
        let (off, _p) = app_with(|_| ());
        let r = off
            .oneshot(from("https://ui.example", "GET", false))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert!(!r
            .headers()
            .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));

        let get = |k: &str| {
            (k == "IMPROV_CORS_ORIGINS")
                .then(|| "https://ui.example, http://localhost:8080/".to_owned())
        };
        let (on, _p) = app_with(|s| s.configure(&get).unwrap());
        let r = on
            .clone()
            .oneshot(from("https://ui.example", "OPTIONS", true))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NO_CONTENT, "preflight before auth");
        assert_eq!(
            r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://ui.example"
        );
        assert!(r.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS]
            .to_str()
            .unwrap()
            .contains("authorization"));
        let r = on
            .clone()
            .oneshot(from("http://localhost:8080", "GET", false))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(
            r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "http://localhost:8080"
        );
        assert_eq!(r.headers()[header::VARY], "origin");
        for other in [
            from("https://evil.example", "GET", false),
            from("https://evil.example", "OPTIONS", true),
        ] {
            let r = on.clone().oneshot(other).await.unwrap();
            assert!(!r
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
            assert_ne!(r.status(), StatusCode::NO_CONTENT);
        }
        // Without the token the API still refuses an allowed origin.
        let mut req = from("https://ui.example", "GET", false);
        req.headers_mut().remove(header::AUTHORIZATION);
        let r = on.oneshot(req).await.unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            r.headers()[header::ACCESS_CONTROL_ALLOW_ORIGIN],
            "https://ui.example"
        );
        // Bad values are refused.
        for bad in ["*", "ui.example", "https://ui.example/app", "ftp://x"] {
            assert!(cors_origins(Some(bad)).is_err(), "{bad}");
        }
        assert_eq!(cors_origins(None).unwrap(), Vec::<String>::new());
        assert_eq!(cors_origins(Some(" , ")).unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn health_ok() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(Request::get("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        assert_eq!(&bytes[..], b"ok");
    }

    #[tokio::test]
    async fn lists_measures() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(Request::get("/measures").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        let arr = v.as_array().unwrap();
        assert_eq!(arr.len(), 3);
        let revenue = arr.iter().find(|m| m["name"] == "Revenue").unwrap();
        assert_eq!(revenue["kind"], "derived");
        let price = arr.iter().find(|m| m["name"] == "Price").unwrap();
        assert_eq!(price["kind"], "input");
        assert_eq!(price["categories"], json!(["Product"]));
    }

    #[tokio::test]
    async fn derived_values_match_known_revenue() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::get("/measures/102/values")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        let cells = v.as_array().unwrap();
        assert_eq!(cells.len(), 4);
        // Collect values keyed by the readable coordinate.
        let mut got = std::collections::HashMap::new();
        for c in cells {
            let coord = serde_json::to_string(&c["coord"]).unwrap();
            got.insert(coord, c["value"].as_f64().unwrap());
        }
        // Revenue[2025,WidgetA] = 10*100 = 1000
        let key = |t: &str, p: &str| {
            serde_json::to_string(&json!([["Product", p], ["Time", t]])).unwrap()
        };
        assert_eq!(got[&key("2025", "WidgetA")], 1000.0);
        assert_eq!(got[&key("2025", "WidgetB")], 1000.0);
        assert_eq!(got[&key("2026", "WidgetA")], 1200.0);
        assert_eq!(got[&key("2026", "WidgetB")], 1600.0);
    }

    #[tokio::test]
    async fn input_values_returned() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::get("/measures/100/values")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cells = body_json(resp).await;
        assert_eq!(cells.as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn unknown_measure_is_404() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::get("/measures/999/values")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn nl_parse_price_times_quantity() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::post("/nl/parse")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"text": "price times quantity"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        // Formula -> Expr::BinaryOp(Mul, Ref(100), Ref(101)).
        let op = &v["expr"]["BinaryOp"];
        assert_eq!(op[0], "Mul");
    }

    #[tokio::test]
    async fn nl_parse_unknown_measure_is_400() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::post("/nl/parse")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"text": "widgets times quantity"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn malformed_body_is_400_no_panic() {
        let (app, _p) = seeded_app();
        let resp = app
            .clone()
            .oneshot(
                Request::post("/nl/parse")
                    .header("content-type", "application/json")
                    .body(Body::from("{ not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        // Missing required field also 400.
        let resp = app
            .oneshot(
                Request::post("/nl/parse")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"nope": 1}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    /// C3b: the deepest allowed formula, as JSON bodies (past serde_json's
    /// 128 levels), parses and describes; one level more is refused. On
    /// worker threads of 2 MiB, tokio's default.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn formulas_at_the_depth_limit_go_through_the_json_bodies() {
        let (app, _p) = seeded_app();
        let limit = improv_core_model::MAX_FORMULA_DEPTH;
        let parse = |n: usize| {
            let text = vec!["price"; n].join(" plus ");
            post_json("/nl/parse", json!({ "text": text }).to_string())
        };
        let resp = app.clone().oneshot(parse(limit + 1)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(
            String::from_utf8_lossy(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
                .contains("(257 levels; the limit is 256)")
        );
        let resp = app.clone().oneshot(parse(limit)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let formula = String::from_utf8(bytes.to_vec()).unwrap();
        let describe = |f: &str| post_json("/nl/describe", format!("{{\"formula\":{f}}}"));
        let resp = app.clone().oneshot(describe(&formula)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&text).into_owned();
        assert_eq!(text.matches(" plus ").count(), limit - 1, "{text:.80}");
        // Nested calls: 3 JSON levels each, 770 in all.
        let abs = |n: usize| {
            let mut e = r#"{"Ref":[100,{"by":[],"over":[],"except":[]}]}"#.to_string();
            for _ in 1..n {
                e = format!(r#"{{"Call":[10,[{e}]]}}"#);
            }
            format!(r#"{{"expr":{e}}}"#)
        };
        let resp = app.clone().oneshot(describe(&abs(limit))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        // Past the JSON bound: refused before it is parsed.
        let resp = app.oneshot(describe(&abs(400))).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn nl_describe_round_trips() {
        let (app, _p) = seeded_app();
        // First parse to get a formula JSON, then describe it.
        let resp = app
            .clone()
            .oneshot(
                Request::post("/nl/parse")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"text": "price times quantity"}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        let formula = body_json(resp).await;
        let resp = app
            .oneshot(
                Request::post("/nl/describe")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"formula": formula}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["text"], "Price times Quantity");
    }

    /// Another process (a second store handle) sets Price[WidgetB] = `v` in
    /// the store at `target`.
    fn other_process_sets_price_b(target: &str, v: f64) {
        let mut other = Store::open(target).unwrap();
        let mut m = other.load_model().unwrap();
        m.set_input(MeasureId(100), price_b(), Value::Number(v));
        other.save_model(&m).unwrap();
    }

    fn price_b() -> Coordinate {
        Coordinate::from_pairs([(CategoryId(2), ItemId(21))])
    }

    async fn get_price_b(app: &Router) -> Option<f64> {
        let req = Request::get("/measures/100/values").body(Body::empty());
        let resp = app.clone().oneshot(req.unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cells = body_json(resp).await;
        let want = json!([["Product", "WidgetB"]]);
        let cell = cells
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["coord"] == want);
        cell.and_then(|c| c["value"].as_f64())
    }

    /// H9: another process saves after the server cached its model; the
    /// server's next GET shows the change, with one reload, and a GET after
    /// that reuses the reloaded copy.
    #[tokio::test]
    async fn outside_write_shows_in_the_next_get() {
        let (_, p) = seeded_app();
        let state = Arc::new(AppState::new(
            p.to_str().unwrap().into(),
            Auth::Disabled,
            None,
        ));
        let app = app(state.clone());
        assert_eq!(get_price_b(&app).await, Some(20.0));
        other_process_sets_price_b(p.to_str().unwrap(), 77.0);
        assert_eq!(get_price_b(&app).await, Some(77.0));
        assert_eq!(get_price_b(&app).await, Some(77.0));
        assert_eq!(loads(&state), 2, "one reload");
    }

    /// How often the older routes loaded the model.
    fn loads(state: &AppState) -> u64 {
        state.older.lock().unwrap().loads
    }

    /// The same against the Postgres store (live: needs `IMPROV_TEST_PG`).
    /// A plain test with its own runtime: a `postgres::Client` owns a runtime
    /// and must not be dropped inside an async context.
    #[test]
    fn outside_write_shows_in_the_next_get_postgres() {
        let Some(url) = pg_url() else { return };
        let url = format!("{url}?model=server_h9_{}", std::process::id());
        Store::open(&url)
            .unwrap()
            .save_model(&revenue_model())
            .unwrap();
        let state = Arc::new(AppState::new(url.clone(), Auth::Disabled, None));
        let app = app(state.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(rt.block_on(get_price_b(&app)), Some(20.0));
        other_process_sets_price_b(&url, 77.0);
        assert_eq!(rt.block_on(get_price_b(&app)), Some(77.0));
        assert_eq!(rt.block_on(get_price_b(&app)), Some(77.0));
        assert_eq!(loads(&state), 2, "one reload");
    }

    /// `IMPROV_TEST_PG` (a URL or a `key=value` DSN) as a `postgres://` URL.
    fn pg_url() -> Option<String> {
        let Ok(dsn) = std::env::var("IMPROV_TEST_PG") else {
            println!("skipped: IMPROV_TEST_PG not set");
            return None;
        };
        if improv_store::is_postgres(&dsn) {
            return Some(dsn);
        }
        let kv: HashMap<_, _> = dsn
            .split_whitespace()
            .filter_map(|p| p.split_once('='))
            .collect();
        let get = |k| kv.get(k).copied().unwrap_or_default();
        Some(format!(
            "postgres://{}:{}@{}/{}",
            get("user"),
            get("password"),
            // The port too: a test server off 5432 must not be missed.
            match get("port") {
                "" => get("host").to_owned(),
                port => format!("{}:{port}", get("host")),
            },
            get("dbname")
        ))
    }

    /// The revenue model in the test database, its Price bound to a table
    /// (WidgetA 10, WidgetB 20), both named `name` and this process: the
    /// model's URL, the table and a connection to change it with. `None`
    /// without `IMPROV_TEST_PG`.
    fn bound_price(name: &str) -> Option<(String, String, postgres::Client)> {
        let db = pg_url()?;
        let t = format!("{name}_{}", std::process::id());
        let url = format!("{db}?model={t}");
        (Store::open(&url).unwrap())
            .save_model(&revenue_model())
            .unwrap();
        let mut sql = postgres::Client::connect(&db, postgres::NoTls).unwrap();
        sql.batch_execute(&format!(
            "DROP TABLE IF EXISTS {t};
             CREATE TABLE {t}(product text PRIMARY KEY, price float8);
             INSERT INTO {t} VALUES ('WidgetA', 10), ('WidgetB', 20);
             DELETE FROM improv.cell c USING improv.model m
               WHERE m.id = c.model_id AND m.name = '{t}' AND measure_id = 100;
             INSERT INTO improv.binding(model_id, measure_id, rel, value_col, dim_cols)
               SELECT id, 100, '{t}'::regclass, 'price', '{{\"Product\": \"product\"}}'
               FROM improv.model WHERE name = '{t}';"
        ))
        .unwrap();
        Some((url, t, sql))
    }

    /// `t`'s prices, WidgetA's first.
    fn prices(sql: &mut postgres::Client, t: &str) -> Vec<f64> {
        let q = format!("SELECT price FROM {t} ORDER BY product");
        let rows = sql.query(&q, &[]).unwrap();
        rows.iter().map(|r| r.get(0)).collect()
    }

    /// A write through the older routes saves its cells and no others: rows
    /// SQL changed in a bound table since the server read them keep what SQL
    /// wrote. A write of such a cell is refused once, as a conflict, and
    /// the reload that follows lets the next one through.
    #[test]
    fn an_older_write_leaves_a_bound_tables_other_rows() {
        let Some((url, t, mut sql)) = bound_price("server_older") else {
            return;
        };
        let state = Arc::new(AppState::new(url, Auth::Disabled, None));
        let app = app(state.clone());
        let rt = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(rt.block_on(get_price_b(&app)), Some(20.0));
        sql.batch_execute(&format!(
            "UPDATE {t} SET price = 99 WHERE product = 'WidgetA';
             UPDATE {t} SET price = 88 WHERE product = 'WidgetB'"
        ))
        .unwrap();
        let post = |uri: &str, body: JsonValue| {
            let resp = app.clone().oneshot(post_cell(uri, body, None));
            rt.block_on(resp).unwrap().status().as_u16()
        };
        let quantity = json!({"coord": {"dims": {"1": 10, "2": 20}}, "value": 5});
        assert_eq!(post("/v1/measures/101/cells", quantity), 200);
        assert_eq!(prices(&mut sql, &t), [99.0, 88.0]);
        let edit = json!([{"measure": 101, "coord": [[1, 10], [2, 21]], "value": 6}]);
        let eval = json!({"edits": edit, "persist": true});
        assert_eq!(post("/v1/measures/102/eval", eval), 200);
        assert_eq!(prices(&mut sql, &t), [99.0, 88.0]);
        let price = json!({"coord": {"dims": {"2": 20}}, "value": 11});
        assert_eq!(post("/v1/measures/100/cells", price.clone()), 409);
        assert_eq!(prices(&mut sql, &t), [99.0, 88.0]);
        assert_eq!(rt.block_on(get_price_b(&app)), Some(88.0));
        assert_eq!(post("/v1/measures/100/cells", price), 200);
        assert_eq!(prices(&mut sql, &t), [11.0, 88.0]);
        // The look at the table that follows finds that write, and no change.
        let copy = || state.older.lock().unwrap().versions;
        let written = copy();
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(rt.block_on(get_price_b(&app)), Some(88.0));
        assert_eq!(copy(), written, "the copy stands");
        // A value the column does not take is the caller's mistake, not ours.
        let int = format!("ALTER TABLE {t} ALTER price TYPE int");
        sql.batch_execute(&int).unwrap();
        let half = json!({"coord": {"dims": {"2": 20}}, "value": 2.5});
        assert_eq!(post("/v1/measures/100/cells", half), 400);
    }

    /// Held by a test that has the test database notify for a while, and by
    /// one that needs it not to.
    static NOTIFIES: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// The GUI routes' authority over a bound table SQL writes too. An edit
    /// or an undo of a row SQL changed is a conflict, not an overwrite, and
    /// the server then has SQL's values. It takes changed rows in without
    /// being asked for them, and its change log names them: on a database
    /// that notifies (as pg_improv does; stood in for here), and on one that
    /// does not, where it looks when it is asked to read.
    #[test]
    fn sql_on_a_bound_table_is_seen_and_not_overwritten() {
        let _alone = NOTIFIES.lock().unwrap_or_else(PoisonError::into_inner);
        use improv_client::wire::{self, CellEdit, EditReq};
        use improv_service::authority::Authority;
        let Some((url, t, mut sql)) = bound_price("server_gui") else {
            return;
        };
        let ann = improv_policy::Principal::user("ann");
        let set = |sql: &mut postgres::Client, product: &str, v: f64| {
            let q = format!("UPDATE {t} SET price = $1 WHERE product = $2");
            sql.execute(&q, &[&v, &product]).unwrap();
        };
        let edit_a = |v: f64| {
            let edits = vec![CellEdit {
                measure: 100,
                at: vec![(2, 20)],
                value: Some(WireValue::Number(v)),
            }];
            wire::Request::Edit(EditReq { edits })
        };
        let shown = |a: &Authority, m: u32| -> Vec<WireValue> {
            let w = a.window(&ann, m, &Default::default()).unwrap();
            w.cells.into_iter().map(|c| c.value).collect()
        };
        let n = WireValue::Number;
        let mut a = Authority::open(&url).unwrap();
        set(&mut sql, "WidgetA", 55.0);
        let r = a.serve(&ann, "s", edit_a(11.0)).unwrap_err();
        assert_eq!(r.status, 409, "{}", r.body.error);
        assert_eq!(prices(&mut sql, &t), [55.0, 20.0]);
        assert_eq!(shown(&a, 100), [n(55.0), n(20.0)]);
        assert_eq!(shown(&a, 102)[0], n(5500.0), "recalculated");
        a.serve(&ann, "s", edit_a(11.0)).unwrap();
        assert_eq!(prices(&mut sql, &t), [11.0, 20.0]);
        set(&mut sql, "WidgetA", 56.0);
        let r = a.serve(&ann, "s", wire::Request::Undo).unwrap_err();
        assert_eq!(r.status, 409, "{}", r.body.error);
        assert_eq!(prices(&mut sql, &t), [56.0, 20.0]);
        let column = |sql: &mut postgres::Client, ty: &str| {
            let q = format!("ALTER TABLE {t} ALTER price TYPE {ty}");
            sql.batch_execute(&q).unwrap();
        };
        column(&mut sql, "int");
        let r = a.serve(&ann, "s", edit_a(2.5)).unwrap_err();
        assert_eq!(r.status, 400, "{}", r.body.error);
        assert!(r.body.error.contains("Price[WidgetA]"), "{}", r.body.error);
        column(&mut sql, "float8");

        // Deleting WidgetA would clear its price, which SQL has changed: a
        // conflict that does not name Price to one who may not see it.
        use improv_service::policy::{Action, Deny, Resource};
        let price = Resource::Measure(MeasureId(100));
        let hide = Deny(vec![("bob".into(), Action::ReadMeasure, price)]);
        let mut b = Authority::with_policy(&url, Box::new(hide)).unwrap();
        set(&mut sql, "WidgetA", 57.0);
        let bob = improv_policy::Principal::user("bob");
        let r = b
            .serve(&bob, "s", wire::Request::DeleteItem(20))
            .unwrap_err();
        assert_eq!(r.status, 409, "{}", r.body.error);
        assert!(!r.body.error.contains("Price"), "{}", r.body.error);
        assert_eq!(prices(&mut sql, &t), [57.0, 20.0]);

        // A database that notifies: the trigger says so to a new listener.
        let has = "SELECT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = 'version_moved')";
        let has: bool = sql.query_one(has, &[]).unwrap().get(0);
        if !has {
            let mut a = Authority::open(&url).unwrap();
            let state = Arc::new(AppState::new(url.clone(), Auth::Disabled, None));
            let app = app(state.clone());
            let rt = tokio::runtime::Runtime::new().unwrap();
            assert_eq!(rt.block_on(get_price_b(&app)), Some(20.0));
            let before = a.version();
            set(&mut sql, "WidgetB", 25.0);
            let soon = |seen: &mut dyn FnMut() -> bool| {
                (0..100).any(|_| {
                    std::thread::sleep(Duration::from_millis(50));
                    seen()
                })
            };
            assert!(soon(&mut || a.refresh().unwrap()), "no notification");
            assert_eq!(shown(&a, 100), [n(57.0), n(25.0)]);
            let c = a.changes_since(&ann, &before).unwrap();
            let at: Vec<u32> = c.cells.iter().map(|c| c.measure).collect();
            assert_eq!((c.reload, at), (false, vec![100, 102, 102]));
            let older = soon(&mut || rt.block_on(get_price_b(&app)) == Some(25.0));
            assert!(older, "the older routes");
            assert_eq!(loads(&state), 2, "and one reload");
            // Two rows for one cell: no load takes that. What was read goes on
            // being served, and the table is looked at again.
            sql.batch_execute(&format!(
                "ALTER TABLE {t} DROP CONSTRAINT {t}_pkey;
                 INSERT INTO {t} VALUES ('WidgetB', 1)"
            ))
            .unwrap();
            for _ in 0..30 {
                std::thread::sleep(Duration::from_millis(50));
                assert!(!a.refresh().unwrap());
            }
            assert_eq!(shown(&a, 100), [n(57.0), n(25.0)]);
            sql.batch_execute(&format!(
                "DELETE FROM {t} WHERE price = 1; UPDATE {t} SET price = 26 WHERE price = 25"
            ))
            .unwrap();
            assert!(soon(&mut || a.refresh().unwrap()), "readable again");
            assert_eq!(shown(&a, 100), [n(57.0), n(26.0)]);
            // A write does not look first, however long ago the last look
            // was: it would take SQL's value for the one it replaces.
            std::thread::sleep(Duration::from_millis(1500));
            set(&mut sql, "WidgetA", 58.0);
            let price = json!({"coord": {"dims": {"2": 20}}, "value": 11});
            let post = app.oneshot(post_cell("/v1/measures/100/cells", price, None));
            assert_eq!(rt.block_on(post).unwrap().status(), StatusCode::CONFLICT);
            // Nor does it take in what a look has found since: the one this
            // refresh asks for, and does not wait for. A refresh can still
            // come upon an earlier look's news, so try a few times.
            let unaware = (1..=5).any(|i| {
                let took = a.refresh().unwrap();
                if took {
                    set(&mut sql, "WidgetA", 58.0 + f64::from(i));
                    std::thread::sleep(Duration::from_millis(1500));
                }
                !took
            });
            assert!(unaware, "each refresh waited for a look at the table");
            std::thread::sleep(Duration::from_millis(500));
            let r = a.serve(&ann, "s", edit_a(11.0)).unwrap_err();
            assert_eq!(r.status, 409, "{}", r.body.error);
            set(&mut sql, "WidgetA", 57.0);
            set(&mut sql, "WidgetB", 20.0);
            sql.batch_execute(
                "CREATE FUNCTION public.improv_test_server_moved() RETURNS trigger
                   LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
                 CREATE TRIGGER version_moved AFTER UPDATE ON improv.model_version
                   FOR EACH ROW EXECUTE FUNCTION public.improv_test_server_moved();",
            )
            .unwrap();
        }
        let mut a = Authority::open(&url).unwrap();
        if !has {
            sql.batch_execute("DROP FUNCTION public.improv_test_server_moved() CASCADE")
                .unwrap();
        }
        let before = a.version();
        set(&mut sql, "WidgetB", 30.0);
        sql.batch_execute(&format!(
            "SELECT pg_notify('improv_' || m.id, v.tx || '.7') FROM improv.model m \
             JOIN improv.model_version v ON v.model_id = m.id WHERE m.name = '{t}'"
        ))
        .unwrap();
        let seen = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            a.refresh().unwrap()
        });
        assert!(seen, "the changed row came in");
        assert_eq!(shown(&a, 100), [n(57.0), n(30.0)]);
        let c = a.changes_since(&ann, &before).unwrap();
        let at: Vec<u32> = c.cells.iter().map(|c| c.measure).collect();
        assert_eq!((c.reload, at), (false, vec![100, 102, 102]));
        assert!(!a.refresh().unwrap(), "once");
    }

    /// What a look at a bound table costs its readers, on a database that
    /// does not notify. After a quiet time the first request waits for one,
    /// so it is not answered from long ago; while requests keep coming none
    /// does, however long a look takes; and nobody looks unasked. The measure
    /// is bound while the server runs.
    #[test]
    fn a_slow_look_at_a_bound_table_holds_nobody_up() {
        let _alone = NOTIFIES.lock().unwrap_or_else(PoisonError::into_inner);
        use improv_client::wire;
        use improv_service::authority::Authority;
        let Some((url, t, mut sql)) = bound_price("server_slow") else {
            return;
        };
        let has = "SELECT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = 'version_moved')";
        if sql.query_one(has, &[]).unwrap().get(0) {
            println!("skipped: this database notifies");
            return;
        }
        // Reading the view takes as long as the table `_pause` says: one
        // time for a look (only its session has a lock_timeout), one for a
        // load.
        sql.batch_execute(&format!(
            "DROP TABLE IF EXISTS {t}_pause; CREATE TABLE {t}_pause AS
               SELECT 0::float8 AS look, 0::float8 AS load;
             CREATE VIEW {t}_view AS SELECT product, price FROM {t},
               (SELECT pg_sleep(CASE current_setting('lock_timeout')
                  WHEN '0' THEN load ELSE look END) FROM {t}_pause) p;
             CREATE TEMP TABLE binding AS SELECT * FROM improv.binding
               WHERE rel = '{t}'::regclass;
             UPDATE binding SET rel = '{t}_view'::regclass;
             DELETE FROM improv.binding WHERE rel = '{t}'::regclass"
        ))
        .unwrap();
        let ann = improv_policy::Principal::user("ann");
        let mut a = Authority::open(&url).unwrap();
        let mut ask = || {
            let asked = std::time::Instant::now();
            let window = wire::Request::Window(100, Default::default());
            let Ok(wire::Response::Cells(w)) = a.serve(&ann, "s", window) else {
                panic!("no window");
            };
            (w.cells.first().map(|c| c.value.clone()), asked.elapsed())
        };
        let looks = |sql: &mut postgres::Client| -> Option<std::time::SystemTime> {
            let q = "SELECT max(query_start) FROM pg_stat_activity \
                     WHERE query LIKE '%hashtext%' || $1 || '%' AND pid <> pg_backend_pid()";
            sql.query_one(q, &[&format!("{t}_view")]).unwrap().get(0)
        };
        let n = |v: f64| Some(WireValue::Number(v));
        assert_eq!(ask().0, None, "nothing is bound");
        sql.batch_execute("INSERT INTO improv.binding SELECT * FROM binding")
            .unwrap();
        // Rows alone ask for a load once a second.
        std::thread::sleep(Duration::from_millis(1100));
        assert_eq!(ask().0, n(10.0), "bound while it runs");
        // Let the look that this asked for end.
        std::thread::sleep(Duration::from_millis(1500));
        let last = looks(&mut sql);
        assert!(last.is_some());
        sql.batch_execute(&format!("UPDATE {t} SET price = 77 WHERE price = 10"))
            .unwrap();
        std::thread::sleep(Duration::from_secs(3));
        assert_eq!(looks(&mut sql), last, "nobody asked");
        assert_eq!(ask().0, n(77.0), "the first answer after a quiet time");

        // One request loads what changed. The next does not take that time
        // for a quiet one.
        sql.batch_execute(&format!(
            "UPDATE {t}_pause SET look = 0.6, load = 3.5;
             UPDATE {t} SET price = 78 WHERE price = 77"
        ))
        .unwrap();
        let loaded = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(100));
            ask().0 == n(78.0)
        });
        assert!(loaded, "the changed row did not come in");
        let next = ask().1;
        assert!(next < Duration::from_millis(400), "it waited {next:?}");

        let last = looks(&mut sql);
        sql.batch_execute(&format!("UPDATE {t}_pause SET look = 2, load = 0"))
            .unwrap();
        let slowest = (0..50).map(|_| {
            std::thread::sleep(Duration::from_millis(100));
            ask().1
        });
        let slowest = slowest.max().unwrap();
        assert!(looks(&mut sql) > last, "it looked meanwhile");
        assert!(slowest < Duration::from_secs(1), "one waited {slowest:?}");
    }

    /// A write after another process's change starts from that change (the
    /// server reloads first), so it keeps it.
    #[tokio::test]
    async fn write_after_another_processes_change_keeps_it() {
        let (app, p) = seeded_app();
        assert_eq!(get_price_b(&app).await, Some(20.0));
        other_process_sets_price_b(p.to_str().unwrap(), 77.0);
        let body = json!({"coord": {"dims": {"2": 20}}, "value": 42.0});
        let resp = app.oneshot(post_cell("/measures/100/cells", body, None));
        assert_eq!(resp.await.unwrap().status(), StatusCode::OK);
        let after = Store::open(p.to_str().unwrap())
            .unwrap()
            .load_model()
            .unwrap();
        assert_eq!(
            after.input(MeasureId(100), &price_b()),
            Some(&Value::Number(77.0))
        );
        let a = Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        assert_eq!(after.input(MeasureId(100), &a), Some(&Value::Number(42.0)));
    }

    /// A save racing another process's commit (between the server's load and
    /// its save) is refused with 409, not saved over it; the retry reloads.
    #[tokio::test]
    async fn save_over_a_racing_write_is_409() {
        let (_, p) = seeded_app();
        let state = Arc::new(AppState::new(
            p.to_str().unwrap().into(),
            Auth::Disabled,
            None,
        ));
        let model = load_model(&state).await.ok().unwrap();
        other_process_sets_price_b(p.to_str().unwrap(), 77.0);
        // Refused by the store, then (a reader has reloaded since the cells
        // were checked) by the copy: either way nothing is written.
        for _ in 0..2 {
            let cells = vec![(MeasureId(100), price_b(), Some(Value::Number(1.0)))];
            let err = save_cells(&state, model.clone(), cells).await.err();
            let resp = err.unwrap().into_response();
            assert_eq!(resp.status(), StatusCode::CONFLICT);
            assert!(body_json(resp).await["error"]
                .as_str()
                .unwrap()
                .contains("reload"));
            let m = load_model(&state).await.ok().unwrap();
            assert_eq!(
                m.input(MeasureId(100), &price_b()),
                Some(&Value::Number(77.0))
            );
        }
    }

    #[tokio::test]
    async fn set_cell_persists() {
        let (app, _p) = seeded_app();
        let body = json!({
            "coord": {"dims": {"2": 20}},
            "value": 42.0
        });
        let resp = app
            .clone()
            .oneshot(
                Request::post("/measures/100/cells")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // Re-read Price values; WidgetA should now be 42.
        let resp = app
            .oneshot(
                Request::get("/measures/100/values")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cells = body_json(resp).await;
        let has_42 = cells
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["value"].as_f64() == Some(42.0));
        assert!(has_42, "updated cell value should persist");
    }

    // Read Revenue[2025,WidgetA] from a /values or /eval response body.
    fn revenue_2025_widgeta(cells: &JsonValue) -> Option<f64> {
        let want = json!([["Product", "WidgetA"], ["Time", "2025"]]);
        cells
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["coord"] == want)
            .and_then(|c| c["value"].as_f64())
    }

    #[tokio::test]
    async fn eval_what_if_does_not_persist() {
        let (app, _p) = seeded_app();
        // Set Quantity[2025,WidgetA] (time cat 1/item 10, product cat 2/item 20)
        // from 100 to 200 -> Revenue there should be 10*200 = 2000 in response.
        let body = json!({
            "edits": [{"measure": 101, "coord": [[1, 10], [2, 20]], "value": 200.0}]
        });
        let resp = app
            .clone()
            .oneshot(
                Request::post("/measures/102/eval")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cells = body_json(resp).await;
        assert_eq!(revenue_2025_widgeta(&cells), Some(2000.0));

        // Without persist, the stored model is untouched: GET /values still 1000.
        let resp = app
            .oneshot(
                Request::get("/measures/102/values")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cells = body_json(resp).await;
        assert_eq!(revenue_2025_widgeta(&cells), Some(1000.0));
    }

    #[tokio::test]
    async fn eval_with_persist_writes_through() {
        let (app, _p) = seeded_app();
        let body = json!({
            "persist": true,
            "edits": [{"measure": 101, "coord": [[1, 10], [2, 20]], "value": 200.0}]
        });
        let resp = app
            .clone()
            .oneshot(
                Request::post("/measures/102/eval")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let cells = body_json(resp).await;
        assert_eq!(revenue_2025_widgeta(&cells), Some(2000.0));

        // With persist, GET /values now reflects the change: 10*200 = 2000.
        let resp = app
            .oneshot(
                Request::get("/measures/102/values")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let cells = body_json(resp).await;
        assert_eq!(revenue_2025_widgeta(&cells), Some(2000.0));
    }

    #[tokio::test]
    async fn eval_on_input_measure_is_400() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::post("/measures/101/eval")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"edits": []}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn eval_unknown_measure_is_404() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::post("/measures/999/eval")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"edits": []}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn eval_malformed_body_is_400_no_panic() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::post("/measures/102/eval")
                    .header("content-type", "application/json")
                    .body(Body::from("{ not json"))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn authed_health_is_public() {
        let (app, _p) = authed_app("secret");
        let resp = app.oneshot(get_with_bearer("/health", None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn authed_protected_route_requires_token() {
        let (app, _p) = authed_app("secret");
        // No header -> 401.
        let resp = app
            .clone()
            .oneshot(get_with_bearer("/measures", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(resp.headers()[header::WWW_AUTHENTICATE], "Bearer");
        // Wrong token -> 401 too.
        let resp = app
            .clone()
            .oneshot(get_with_bearer("/measures", Some("nope")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        // Correct token -> 200.
        let resp = app
            .oneshot(get_with_bearer("/measures", Some("secret")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn scheduler_status_is_protected_and_reports_disabled() {
        // Disabled scheduler (test apps carry `scheduler_status: None`).
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(
                Request::get("/scheduler/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v = body_json(resp).await;
        assert_eq!(v["enabled"], false);

        // Auth still gates it like any other protected route.
        let (app, _p) = authed_app("secret");
        let resp = app
            .oneshot(get_with_bearer("/scheduler/status", None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    fn post_json(uri: &str, body: String) -> Request<Body> {
        Request::post(uri)
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn over_limit_body_is_413() {
        let (app, _p) = seeded_app();
        let big = format!("{{\"text\":\"{}\"}}", "x".repeat(MAX_BODY_BYTES + 1));
        let resp = app.oneshot(post_json("/nl/parse", big)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn too_many_edits_is_400() {
        let (app, _p) = seeded_app();
        let edit = json!({"measure": 101, "coord": [[1, 10], [2, 20]], "value": 1.0});
        let body = json!({ "edits": vec![edit; MAX_EDITS + 1] }).to_string();
        assert!(
            body.len() < MAX_BODY_BYTES,
            "must hit the edit cap, not the body cap"
        );
        let resp = app
            .oneshot(post_json("/measures/102/eval", body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert!(body_json(resp).await["error"]
            .as_str()
            .unwrap()
            .contains("too many edits"));
    }

    // Slow-loris: a partial request must be dropped once the header timeout
    // passes, not held open forever. Returns the time until the server closes.
    async fn partial_request_closed_after(header_timeout: Duration) -> Duration {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (app, _p) = seeded_app();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(listener, app, limits(header_timeout), None));
        let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
        c.write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        let start = std::time::Instant::now();
        let mut buf = Vec::new();
        // EOF (or a reset) is the server hanging up; cap the wait well past it.
        let _ = tokio::time::timeout(header_timeout * 3, c.read_to_end(&mut buf))
            .await
            .expect("server should close a stalled connection");
        server.abort();
        start.elapsed()
    }

    #[tokio::test]
    async fn slow_loris_closed_fast_timeout() {
        let t = partial_request_closed_after(Duration::from_millis(200)).await;
        assert!(t < Duration::from_secs(2), "closed after {t:?}");
    }

    #[tokio::test]
    #[ignore = "takes ~10 s (default header timeout)"]
    async fn slow_loris_closed_default_timeout() {
        let t = partial_request_closed_after(HEADER_READ_TIMEOUT).await;
        assert!(t < Duration::from_secs(11), "closed after {t:?}");
    }

    #[tokio::test]
    async fn internal_error_hides_store_path() {
        let state = Arc::new(AppState::new(
            "/nonexistent-improv-dir/secret-store.db".into(),
            Auth::Disabled,
            None,
        ));
        let resp = app(state)
            .oneshot(Request::get("/measures").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains("nonexistent-improv-dir"),
            "path leaked: {text}"
        );
        let v: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["error"], "internal error");
        assert!(v["request_id"].as_u64().is_some());
    }

    #[test]
    fn ct_eq_and_find_token() {
        assert!(ct_eq(b"secret", b"secret"));
        assert!(!ct_eq(b"secret", b"secreT"));
        assert!(!ct_eq(b"secret", b"secret2"));
        assert!(!ct_eq(b"", b"x"));
        let toks = [
            token("a", Scope::Read, "a1"),
            token("b", Scope::Write, "b2"),
        ];
        assert_eq!(find_token(&toks, "b2").map(|t| t.name.as_str()), Some("b"));
        assert_eq!(find_token(&toks, "a1").map(|t| t.name.as_str()), Some("a"));
        assert!(find_token(&toks, "b").is_none());
    }

    /// Without tokens a page on another site must not reach the model by
    /// pointing its own name at this server. An address or `localhost`
    /// still does, as do any name with a token or over TLS.
    #[tokio::test]
    async fn an_open_server_answers_only_to_its_own_address() {
        let ask = |app: &Router, method: &str, uri: &str, host: &str| {
            let mut r = Request::builder().method(method).uri(uri);
            if !host.is_empty() {
                r = r.header("host", host);
            }
            let r = r
                .header("content-type", "application/json")
                .header("authorization", "Bearer s3cret")
                .body(Body::from(r#"{"name":"Owned"}"#));
            app.clone().oneshot(r.unwrap())
        };
        let (open, path) = seeded_app();
        for evil in [
            "evil.example",
            "evil.example:3000",
            "127.0.0.1.evil.example:3000",
            "localhost.evil.example",
            "notlocalhost",
            "[::1].evil.example",
        ] {
            let r = ask(&open, "GET", "/v1/structure", evil).await.unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{evil}");
            let e = body_json(r).await["error"].as_str().unwrap().to_owned();
            assert!(e.contains(evil) && e.contains("token"), "{e}");
            let r = ask(&open, "PUT", "/items/20", evil).await.unwrap();
            assert_eq!(r.status(), StatusCode::FORBIDDEN, "{evil}");
        }
        let m = Store::open(path.to_str().unwrap()).unwrap().load_model();
        assert_eq!(m.unwrap().items[&ItemId(20)].name.0, "WidgetA");
        for own in [
            "localhost:3000",
            "LocalHost",
            "improv.localhost:3000",
            "127.0.0.1:3000",
            "[::1]:3000",
            "192.0.2.7",
            "",
        ] {
            let r = ask(&open, "GET", "/v1/structure", own).await.unwrap();
            assert_eq!(r.status(), StatusCode::OK, "{own}");
        }
        // Nothing about the model there: a probe may use any name.
        let r = ask(&open, "GET", "/health", "evil.example").await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);

        let (tokens, _p) = app_with(|_| ());
        let (tls, _q) = app_with(|s| {
            s.auth = Auth::Disabled;
            s.tls = true;
        });
        for app in [tokens, tls] {
            let r = ask(&app, "GET", "/v1/structure", "improv.example.com");
            assert_eq!(r.await.unwrap().status(), StatusCode::OK);
        }
    }

    /// Nor may such a page press Undo, which a browser lets it send
    /// without asking: only a page whose origin is listed.
    #[tokio::test]
    async fn an_open_server_takes_no_writes_from_other_sites() {
        let (_, path) = seeded_app();
        let mut state = AppState::new(path.to_str().unwrap().into(), Auth::Disabled, None);
        let env = [("IMPROV_CORS_ORIGINS", "https://ui.example.com")];
        state.configure(&lookup(&env)).unwrap();
        let app = app(Arc::new(state));
        let undo = |site: &str, origin: &str| {
            let r = Request::post("/v1/undo")
                .header("host", "127.0.0.1:3000")
                .header("sec-fetch-site", site)
                .header("origin", origin);
            app.clone().oneshot(r.body(Body::empty()).unwrap())
        };
        let r = undo("cross-site", "https://evil.example").await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        // There is nothing to undo, which is another refusal.
        for (site, origin) in [
            ("cross-site", "https://ui.example.com"),
            ("same-origin", "http://127.0.0.1:3000"),
        ] {
            let r = undo(site, origin).await.unwrap();
            assert_eq!(r.status(), StatusCode::BAD_REQUEST, "{site} {origin}");
        }
    }

    /// Address x auth x TLS x the two opt-ins: who may listen where.
    #[test]
    fn startup_check_refuses_open_and_plain_tokens_off_loopback() {
        let open = Auth::Disabled;
        let toks = Auth::Tokens(vec![token("t", Scope::Write, "s")]);
        let lo: SocketAddr = "127.0.0.1:3000".parse().unwrap();
        let lo6: SocketAddr = "[::1]:3000".parse().unwrap();
        let any: SocketAddr = "0.0.0.0:3000".parse().unwrap();
        let lan: SocketAddr = "192.168.1.5:3000".parse().unwrap();
        let ok = |a, auth, tls, o, p| startup_check(a, auth, tls, o, p).is_ok();
        for a in [lo, lo6] {
            for tls in [false, true] {
                assert!(ok(a, &open, tls, None, None) && ok(a, &toks, tls, None, None));
            }
        }
        for a in [any, lan] {
            for tls in [false, true] {
                assert!(!ok(a, &open, tls, None, None));
                assert!(!ok(a, &open, tls, Some("0"), Some("1")));
                assert!(ok(a, &open, tls, Some("1"), None));
            }
            // Tokens: TLS, or the explicit opt-in to plain HTTP.
            assert!(ok(a, &toks, true, None, None));
            assert!(!ok(a, &toks, false, None, None));
            assert!(!ok(a, &toks, false, Some("1"), Some("0")));
            assert!(ok(a, &toks, false, None, Some("1")));
        }
        let e = startup_check(any, &toks, false, None, None).unwrap_err();
        assert!(
            e.contains("--tls-cert and --tls-key") && e.contains("IMPROV_ALLOW_PLAIN=1"),
            "{e}"
        );
    }

    /// A CA, and a certificate for 127.0.0.1 and localhost it signed, in
    /// PEM files: (CA, cert, key).
    fn tls_files() -> (
        rustls::pki_types::CertificateDer<'static>,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca =
            rcgen::CertifiedIssuer::self_signed(ca, rcgen::KeyPair::generate().unwrap()).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".into(), "localhost".into()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        let (cert_file, key_file) = (temp_path("cert.pem"), temp_path("key.pem"));
        std::fs::write(&cert_file, leaf.pem() + &ca.pem()).unwrap();
        std::fs::write(&key_file, key.serialize_pem()).unwrap();
        (ca.der().clone(), cert_file, key_file)
    }

    #[test]
    fn tls_acceptor_reports_bad_files() {
        let (_, cert, key) = tls_files();
        assert!(tls_acceptor(&cert, &key).is_ok());
        let missing = std::path::Path::new("/nonexistent/improv.pem");
        let e = tls_acceptor(missing, &key).err().unwrap();
        assert!(e.starts_with("/nonexistent/improv.pem: "), "{e}");
        let e = tls_acceptor(&cert, missing).err().unwrap();
        assert!(e.starts_with("/nonexistent/improv.pem: "), "{e}");
        // The key file as the chain: no certificate in it.
        let e = tls_acceptor(&key, &key).err().unwrap();
        assert!(e.contains("no certificate in it"), "{e}");
        // Another key: it does not match the certificate.
        let (_, _, other) = tls_files();
        let e = tls_acceptor(&cert, &other).err().unwrap();
        assert!(e.starts_with("--tls-cert and --tls-key: "), "{e}");
    }

    /// Over a real socket with `--tls-cert`/`--tls-key`: a client that
    /// trusts the CA gets HTTP/1.1 over ALPN, and a plain-HTTP request gets
    /// no HTTP answer.
    #[tokio::test]
    async fn tls_listener_serves_https_and_drops_plain_http() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (ca, cert, key) = tls_files();
        let (app, _p) = seeded_app();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let acceptor = tls_acceptor(&cert, &key).unwrap();
        let server = tokio::spawn(serve(
            listener,
            app,
            limits(HEADER_READ_TIMEOUT),
            Some(acceptor),
        ));

        let mut roots = rustls::RootCertStore::empty();
        roots.add(ca).unwrap();
        let mut client = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        client.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let name = rustls::pki_types::ServerName::try_from("127.0.0.1").unwrap();
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut tls = connector.connect(name, tcp).await.unwrap();
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"http/1.1"[..]));
        tls.write_all(b"GET /v1/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        tls.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 200"), "{resp}");

        let mut plain = tokio::net::TcpStream::connect(addr).await.unwrap();
        plain
            .write_all(b"GET /v1/health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut buf = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), plain.read_to_end(&mut buf))
            .await
            .expect("the server should drop a plain-HTTP client");
        assert!(!buf.starts_with(b"HTTP/"), "plain HTTP was answered");
        server.abort();
    }

    fn post_cell(uri: &str, body: JsonValue, token: Option<&str>) -> Request<Body> {
        let mut b = Request::post(uri).header("content-type", "application/json");
        if let Some(t) = token {
            b = b.header("authorization", format!("Bearer {t}"));
        }
        b.body(Body::from(body.to_string())).unwrap()
    }

    #[tokio::test]
    async fn write_to_derived_or_unknown_measure_is_rejected() {
        let (app, _p) = seeded_app();
        let cell = json!({"coord": {"dims": {"1": 10, "2": 20}}, "value": 1.0});
        let resp = app
            .clone()
            .oneshot(post_cell("/measures/102/cells", cell.clone(), None));
        assert_eq!(resp.await.unwrap().status(), StatusCode::BAD_REQUEST);
        let resp = app
            .clone()
            .oneshot(post_cell("/measures/999/cells", cell, None));
        assert_eq!(resp.await.unwrap().status(), StatusCode::NOT_FOUND);
        // /eval edits must target an existing input measure too.
        for m in [102, 999] {
            let body = json!({"persist": true,
                "edits": [{"measure": m, "coord": [[1, 10], [2, 20]], "value": 1.0}]});
            let resp = app
                .clone()
                .oneshot(post_cell("/measures/102/eval", body, None));
            assert_eq!(
                resp.await.unwrap().status(),
                StatusCode::BAD_REQUEST,
                "measure {m}"
            );
        }
    }

    #[tokio::test]
    async fn write_with_bad_coordinate_is_400() {
        let (app, _p) = seeded_app();
        // Price is dimensioned by Product (cat 2) only.
        for dims in [
            json!({"1": 10}),          // wrong category
            json!({"2": 10}),          // item 10 belongs to Time, not Product
            json!({"2": 20, "1": 10}), // extra dimension
            json!({"2": 99}),          // unknown item
            json!({}),                 // missing dimension
        ] {
            let body = json!({"coord": {"dims": dims}, "value": 1.0});
            let resp = app
                .clone()
                .oneshot(post_cell("/measures/100/cells", body, None));
            assert_eq!(
                resp.await.unwrap().status(),
                StatusCode::BAD_REQUEST,
                "{dims}"
            );
        }
        for coord in [json!([[2, 20]]), json!([[1, 10], [1, 11], [2, 20]])] {
            let body = json!({"edits": [{"measure": 101, "coord": coord, "value": 1.0}]});
            let resp = app
                .clone()
                .oneshot(post_cell("/measures/102/eval", body, None));
            assert_eq!(
                resp.await.unwrap().status(),
                StatusCode::BAD_REQUEST,
                "{coord}"
            );
        }
    }

    #[test]
    fn validate_write_rejects_non_finite() {
        let m = revenue_model();
        let c = Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        let check = |v| validate_write(&m, MeasureId(100), &c, v, true);
        assert!(check(Some(1.0)).is_ok());
        assert!(check(None).is_ok());
        for v in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(check(Some(v)).is_err());
        }
    }

    /// The older write routes hold a value to its measure's type, and leave
    /// a measure its source fills alone, as `/v1/cells` does: a number in a
    /// Boolean measure made a Postgres model unopenable. An enum's index is
    /// stored as one. A what-if edit is typed too, and may vary a filled
    /// measure, since it writes nothing.
    #[tokio::test]
    async fn older_writes_check_the_type_and_the_source() {
        let mut m = revenue_model();
        for (id, name, value_type) in [
            (200, "Active", ValueType::Boolean),
            (201, "Feed", ValueType::Number),
            (202, "Grade", ValueType::Enum),
        ] {
            m.add_measure(Measure {
                id: MeasureId(id),
                name: Name(name.into()),
                value_type,
                categories: vec![CategoryId(2)],
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
        }
        let source = improv_core_model::SqlSource {
            query: "SELECT p, v FROM t".into(),
            dimension_columns: vec!["p".into()],
            value_column: "v".into(),
            refresh_policy: improv_core_model::RefreshPolicy::Manual,
        };
        m.sql_sources.insert(MeasureId(201), source);
        let (app, path) = seeded_app();
        let load = || Store::open(path.to_str().unwrap()).unwrap().load_model();
        Store::open(path.to_str().unwrap())
            .unwrap()
            .save_model(&m)
            .unwrap();
        for (id, persist, status, words) in [
            (200, true, 400, "Active: this measure holds true or false"),
            (200, false, 400, "Active: this measure holds true or false"),
            (201, true, 400, "Feed is filled from its source"),
            (201, false, 200, ""),
            (102, true, 400, "Revenue is computed: edit its formula"),
        ] {
            let coord = match id {
                102 => json!([[1, 10], [2, 20]]),
                _ => json!([[2, 20]]),
            };
            let edits = json!([{"measure": id, "coord": coord, "value": 5}]);
            let eval = json!({"edits": edits, "persist": persist});
            let dims: serde_json::Map<String, JsonValue> = (coord.as_array().unwrap().iter())
                .map(|p| (p[0].to_string(), p[1].clone()))
                .collect();
            let set = json!({"coord": {"dims": dims}, "value": 5});
            let mut reqs = vec![post_cell("/v1/measures/102/eval", eval, None)];
            if persist {
                reqs.push(post_cell(&format!("/v1/measures/{id}/cells"), set, None));
            }
            for r in reqs {
                let uri = r.uri().to_string();
                let resp = app.clone().oneshot(r).await.unwrap();
                assert_eq!(resp.status().as_u16(), status, "{uri} {id}");
                if status == 400 {
                    assert_eq!(body_json(resp).await["error"], words, "{uri} {id}");
                }
            }
        }
        assert_eq!(load().unwrap().inputs, m.inputs, "nothing was written");
        let grade = json!({"coord": {"dims": {"2": 20}}, "value": 3});
        let r = app.oneshot(post_cell("/v1/measures/202/cells", grade, None));
        assert_eq!(r.await.unwrap().status(), StatusCode::OK);
        let at = Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        assert_eq!(
            load().unwrap().input(MeasureId(202), &at),
            Some(&Value::Enum(3))
        );
    }

    #[tokio::test]
    async fn read_only_token_can_read_not_write() {
        let app = app(scoped_state(&[]));
        let resp = app
            .clone()
            .oneshot(get_with_bearer("/measures", Some("rsecret-7a1d")));
        assert_eq!(resp.await.unwrap().status(), StatusCode::OK);
        let cell = json!({"coord": {"dims": {"2": 20}}, "value": 5.0});
        let resp = app.clone().oneshot(post_cell(
            "/measures/100/cells",
            cell.clone(),
            Some("rsecret-7a1d"),
        ));
        assert_eq!(resp.await.unwrap().status(), StatusCode::FORBIDDEN);
        let edit = json!([{"measure": 101, "coord": [[1, 10], [2, 20]], "value": 1.0}]);
        let persist = json!({"persist": true, "edits": edit});
        let resp = app.clone().oneshot(post_cell(
            "/measures/102/eval",
            persist,
            Some("rsecret-7a1d"),
        ));
        assert_eq!(resp.await.unwrap().status(), StatusCode::FORBIDDEN);
        let what_if = json!({"edits": edit});
        let resp = app.clone().oneshot(post_cell(
            "/measures/102/eval",
            what_if,
            Some("rsecret-7a1d"),
        ));
        assert_eq!(resp.await.unwrap().status(), StatusCode::OK);
        let resp = app.oneshot(post_cell("/measures/100/cells", cell, Some("wsecret-9f3c")));
        assert_eq!(resp.await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_writes_do_not_lose_updates() {
        let (app, _p) = seeded_app();
        let mut tasks = Vec::new();
        for (t, p) in [(10, 20), (10, 21), (11, 20), (11, 21)] {
            let app = app.clone();
            tasks.push(tokio::spawn(async move {
                let body = json!({"coord": {"dims": {"1": t, "2": p}}, "value": 1000.0 + f64::from(t * 100 + p)});
                app.oneshot(post_cell("/measures/101/cells", body, None)).await.unwrap().status()
            }));
        }
        for t in tasks {
            assert_eq!(t.await.unwrap(), StatusCode::OK);
        }
        let resp = app.oneshot(
            Request::get("/measures/101/values")
                .body(Body::empty())
                .unwrap(),
        );
        let cells = body_json(resp.await.unwrap()).await;
        let mut vals: Vec<f64> = cells
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["value"].as_f64().unwrap())
            .collect();
        vals.sort_by(f64::total_cmp);
        assert_eq!(
            vals,
            vec![2020.0, 2021.0, 2120.0, 2121.0],
            "an update was lost"
        );
    }

    #[tokio::test]
    async fn reads_share_one_load_until_a_write() {
        let (_, path) = seeded_app();
        let state = Arc::new(AppState::new(
            path.to_str().unwrap().into(),
            Auth::Disabled,
            None,
        ));
        let app = app(state.clone());
        let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
        for uri in ["/measures", "/measures/102/values"] {
            let resp = app.clone().oneshot(get(uri)).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(loads(&state), 1, "two GETs, one load");

        // A write replaces the cache: the next read sees it without reloading.
        let body = json!({"coord": {"dims": {"2": 20}}, "value": 42.0});
        let resp = app
            .clone()
            .oneshot(post_cell("/measures/100/cells", body, None));
        assert_eq!(resp.await.unwrap().status(), StatusCode::OK);
        let resp = app.oneshot(get("/measures/100/values")).await.unwrap();
        let cells = body_json(resp).await;
        assert!(cells.as_array().unwrap().iter().any(|c| c["value"] == 42.0));
        assert_eq!(loads(&state), 1);
    }

    fn names(auth: &Auth) -> Vec<(String, Scope)> {
        match auth {
            Auth::Disabled => vec![],
            Auth::Tokens(t) => t.iter().map(|t| (t.name.clone(), t.scope)).collect(),
        }
    }

    #[test]
    fn auth_from_lookup_reads_every_source() {
        let file = temp_path("tokens");
        std::fs::write(&file, "# ops\n\nci : read : c:i\n  admin:write:root \n").unwrap();
        let f = file.to_str().unwrap();
        let env = [
            ("IMPROV_API_TOKEN", " solo "),
            ("IMPROV_API_TOKENS", "a, b,,"),
            ("IMPROV_API_TOKENS_RO", "r"),
            ("IMPROV_API_TOKEN_FILE", f),
        ];
        let auth = Auth::from_lookup(&lookup(&env)).unwrap();
        let (w, r) = (Scope::Write, Scope::Read);
        let want = [
            ("IMPROV_API_TOKEN", w),
            ("IMPROV_API_TOKENS#1", w),
            ("IMPROV_API_TOKENS#2", w),
            ("IMPROV_API_TOKENS_RO#1", r),
            ("ci", r),
            ("admin", w),
        ];
        assert_eq!(names(&auth), want.map(|(n, s)| (n.to_string(), s)));
        let Auth::Tokens(t) = &auth else { panic!() };
        assert_eq!(t[0].secret, "solo");
        assert_eq!(t[4].secret, "c:i", "a secret may contain ':'");

        // A blank single token is ignored; read tokens alone still enable auth.
        let env = [("IMPROV_API_TOKEN", "  "), ("IMPROV_API_TOKENS_RO", "r")];
        let auth = Auth::from_lookup(&lookup(&env)).unwrap();
        assert_eq!(names(&auth), [("IMPROV_API_TOKENS_RO#1".into(), r)]);
        assert!(matches!(
            Auth::from_lookup(&lookup(&[])),
            Ok(Auth::Disabled)
        ));
    }

    #[test]
    fn auth_from_lookup_rejects_bad_sources() {
        let err = |env: &[(&str, &str)]| Auth::from_lookup(&lookup(env)).err().unwrap();
        let missing = temp_path("no-such-tokens");
        let e = err(&[("IMPROV_API_TOKEN_FILE", missing.to_str().unwrap())]);
        assert!(e.starts_with("IMPROV_API_TOKEN_FILE"), "{e}");
        let bad = temp_path("bad-tokens");
        std::fs::write(&bad, "ok:read:x\nnope\n").unwrap();
        let e = err(&[("IMPROV_API_TOKEN_FILE", bad.to_str().unwrap())]);
        assert!(e.contains("line 2"), "{e}");
        // The same secret twice (a read and a write) would be ambiguous.
        let e = err(&[("IMPROV_API_TOKEN", "s"), ("IMPROV_API_TOKENS_RO", "s")]);
        assert!(e.contains("repeat"), "{e}");
        let dup = temp_path("dup-tokens");
        std::fs::write(&dup, "x:read:1\nx:write:2\n").unwrap();
        let e = err(&[("IMPROV_API_TOKEN_FILE", dup.to_str().unwrap())]);
        assert!(e.contains("x and x"), "{e}");
    }

    #[test]
    fn token_file_lines() {
        for bad in ["a:admin:s", "a:read", ":read:s", "a:write:", "a"] {
            assert!(parse_token_file(bad).is_err(), "{bad}");
        }
        let t = parse_token_file("# c\n x:write:y \n").unwrap();
        assert_eq!((t[0].name.as_str(), t[0].scope), ("x", Scope::Write));
        assert_eq!(t[0].secret, "y");
    }

    #[cfg(unix)]
    #[test]
    fn token_file_mode_is_checked_not_required() {
        use std::os::unix::fs::PermissionsExt;
        for mode in [0o600, 0o644] {
            let f = temp_path("mode-tokens");
            std::fs::write(&f, "m:read:s\n").unwrap();
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(mode)).unwrap();
            let env = [("IMPROV_API_TOKEN_FILE", f.to_str().unwrap())];
            assert_eq!(names(&Auth::from_lookup(&lookup(&env)).unwrap()).len(), 1);
        }
    }

    #[test]
    fn configure_reads_limits_and_rejects_junk() {
        let mut state = AppState::new("x.db".into(), Auth::Disabled, None);
        let log = temp_path("audit.log");
        let env = [
            ("IMPROV_MAX_BODY_BYTES", "100"),
            ("IMPROV_RATE_LIMIT", " 7 "),
            ("IMPROV_AUDIT_LOG", log.to_str().unwrap()),
        ];
        state.configure(&lookup(&env)).unwrap();
        assert_eq!((state.max_body, state.rate.per_min), (100, 7));
        assert!(matches!(state.audit, AuditLog::File(_)));
        for env in [
            [("IMPROV_MAX_BODY_BYTES", "1M")],
            [("IMPROV_RATE_LIMIT", "-1")],
            [("IMPROV_AUDIT_LOG", "/nonexistent-improv-dir/a.log")],
        ] {
            assert!(state.configure(&lookup(&env)).is_err(), "{env:?}");
        }
    }

    #[test]
    fn duckdb_models_are_held_and_others_are_not() {
        let path = temp_path("hold.db");
        assert!(hold_duckdb(path.to_str().unwrap()).unwrap().is_none());
        let duck = format!("duckdb:{}?model=plan", temp_path("hold.duckdb").display());
        let held = hold_duckdb(&duck).unwrap();
        assert!(matches!(held, Some(Store::Duck(_))));
        let e = hold_duckdb("duckdb:/nonexistent-improv/m.duckdb?model=plan")
            .err()
            .unwrap();
        assert!(e.contains("cannot open"), "{e}");
    }

    // Every route's scope, through both the /v1 path and the alias.
    #[tokio::test]
    async fn scopes_gate_every_route() {
        let app = app(scoped_state(&[]));
        let cell = json!({"coord": {"dims": {"2": 20}}, "value": 5.0});
        let what_if = json!({"edits": []});
        let parse = json!({"text": "revenue is price times quantity"});
        let resp = app
            .clone()
            .oneshot(post_cell("/nl/parse", parse.clone(), Some("rsecret-7a1d")));
        let describe = json!({"formula": body_json(resp.await.unwrap()).await});
        let empty = json!({});
        let req = |m: &str, uri: &str, t: Option<&str>| -> Request<Body> {
            let body = match uri.rsplit('/').next().unwrap() {
                "cells" if uri.contains("/measures/") => &cell,
                "eval" => &what_if,
                "parse" => &parse,
                "describe" => &describe,
                _ if gui::ROUTES
                    .iter()
                    .any(|r| uri.ends_with(&r.replace("{id}", "102"))) =>
                {
                    &empty
                }
                _ => &JsonValue::Null,
            };
            let mut b = Request::builder()
                .method(m)
                .uri(uri)
                .header("content-type", "application/json");
            if let Some(t) = t {
                b = b.header("authorization", format!("Bearer {t}"));
            }
            match m {
                "get" => b.body(Body::empty()),
                _ => b.body(Body::from(body.to_string())),
            }
            .unwrap()
        };
        for (method, path, scope, _) in routes() {
            let m = method.to_uppercase();
            for prefix in ["", "/v1"] {
                let uri = format!("{prefix}{}", path.replace("{id}", "102"));
                let uri = uri.replace("102/cells", "100/cells");
                let status = |t| {
                    let r = app.clone().oneshot(req(&m, &uri, t));
                    async { r.await.unwrap().status() }
                };
                let (none, read, write) = (
                    status(None),
                    status(Some("rsecret-7a1d")),
                    status(Some("wsecret-9f3c")),
                );
                let (none, read, write) = (none.await, read.await, write.await);
                let want = match scope {
                    Scope::Public => [StatusCode::OK; 3],
                    Scope::Read => [StatusCode::UNAUTHORIZED, StatusCode::OK, StatusCode::OK],
                    Scope::Write => [
                        StatusCode::UNAUTHORIZED,
                        StatusCode::FORBIDDEN,
                        StatusCode::OK,
                    ],
                };
                // The GUI routes get empty bodies and act on fixed ids, so
                // a token that passes the gate may still be refused for the
                // request itself (400, 404): never 401 or 403.
                if gui::ROUTES.contains(&path) {
                    let passed =
                        |s: StatusCode| s != StatusCode::UNAUTHORIZED && s != StatusCode::FORBIDDEN;
                    assert_eq!([none, read], want[..2], "{m} {uri}");
                    assert!(passed(write), "{m} {uri}: {write}");
                    continue;
                }
                assert_eq!([none, read, write], want, "{m} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn body_limit_is_configurable() {
        let app = app(scoped_state(&[("IMPROV_MAX_BODY_BYTES", "64")]));
        let small = json!({"text": "x"}).to_string();
        let big = json!({"text": "x".repeat(64)}).to_string();
        for (body, want) in [(small, 400), (big, 413)] {
            let req = Request::post("/v1/nl/parse")
                .header("content-type", "application/json")
                .header("authorization", "Bearer rsecret-7a1d")
                .body(Body::from(body))
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status().as_u16(), want);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_is_per_token_and_refills() {
        let app = app(scoped_state(&[("IMPROV_RATE_LIMIT", "2")]));
        let status = |t: &'static str| {
            let r = app
                .clone()
                .oneshot(get_with_bearer("/v1/measures", Some(t)));
            async { r.await.unwrap() }
        };
        for _ in 0..2 {
            assert_eq!(status("rsecret-7a1d").await.status(), StatusCode::OK);
        }
        let resp = status("rsecret-7a1d").await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(resp.headers()[header::RETRY_AFTER], "31");
        // Another token has its own bucket.
        assert_eq!(status("wsecret-9f3c").await.status(), StatusCode::OK);
        // Two a minute: one is back after 30 s.
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(status("rsecret-7a1d").await.status(), StatusCode::OK);
        assert_eq!(
            status("rsecret-7a1d").await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        // Bad tokens are limited by address (here: none known), not let through.
        let bad = |_| {
            app.clone()
                .oneshot(get_with_bearer("/v1/measures", Some("x")))
        };
        assert_eq!(bad(()).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(bad(()).await.unwrap().status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            bad(()).await.unwrap().status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[test]
    fn rate_limiter_zero_is_off_and_buckets_are_bounded() {
        let off = RateLimiter::new(0);
        assert!((0..1000).all(|_| off.check("k").is_ok()));
        let rl = RateLimiter::new(1);
        for i in 0..MAX_BUCKETS {
            rl.check(&i.to_string()).unwrap();
        }
        assert!(rl.check("0").is_err(), "a used bucket is remembered");
        // Full of fresh buckets: the next caller starts the table over.
        rl.check("new").unwrap();
        assert_eq!(rl.buckets.lock().unwrap().len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limiter_forgets_idle_callers_first() {
        let rl = RateLimiter::new(1);
        for i in 0..MAX_BUCKETS - 1 {
            rl.check(&i.to_string()).unwrap();
        }
        tokio::time::advance(Duration::from_secs(61)).await;
        rl.check("recent").unwrap();
        rl.check("new").unwrap();
        let b = rl.buckets.lock().unwrap();
        assert_eq!(b.len(), 2, "idle buckets dropped, recent one kept");
        assert!(b.contains_key("recent"));
    }

    // Over a real socket the limiter keys unauthenticated callers by address.
    #[tokio::test]
    async fn rate_limit_by_client_address() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (_, path) = seeded_app();
        let mut state = AppState::new(path.to_str().unwrap().into(), Auth::Disabled, None);
        state
            .configure(&lookup(&[("IMPROV_RATE_LIMIT", "1")]))
            .unwrap();
        let state = Arc::new(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(serve(
            listener,
            app(state),
            limits(HEADER_READ_TIMEOUT),
            None,
        ));
        let mut codes = Vec::new();
        for _ in 0..2 {
            let mut c = tokio::net::TcpStream::connect(addr).await.unwrap();
            let req = b"GET /v1/measures HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n";
            c.write_all(req).await.unwrap();
            let mut buf = String::new();
            c.read_to_string(&mut buf).await.unwrap();
            codes.push(buf[9..12].to_string());
        }
        server.abort();
        assert_eq!(codes, ["200", "429"]);
    }

    fn audit_lines(path: &std::path::Path) -> Vec<JsonValue> {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn audit_log_records_writes_not_reads() {
        let log = temp_path("audit.log");
        let state = scoped_state(&[("IMPROV_AUDIT_LOG", log.to_str().unwrap())]);
        let app = app(state.clone());
        let cell = json!({"coord": {"dims": {"2": 20}}, "value": 5.0});
        let bad_cell = json!({"coord": {"dims": {}}, "value": 5.0});
        let edit = json!([{"measure": 101, "coord": [[1, 10], [2, 20]], "value": 1.0}]);
        let persist = json!({"persist": true, "edits": edit});
        let what_if = json!({"edits": edit});
        for (uri, body, tok, want) in [
            ("/v1/measures/100/cells", &cell, Some("wsecret-9f3c"), 200),
            ("/measures/100/cells", &bad_cell, Some("wsecret-9f3c"), 400),
            ("/v1/measures/100/cells", &cell, Some("rsecret-7a1d"), 403),
            ("/v1/measures/100/cells", &cell, None, 401),
            ("/v1/measures/102/eval", &persist, Some("wsecret-9f3c"), 200),
            ("/v1/measures/102/eval", &persist, Some("rsecret-7a1d"), 403),
            ("/v1/measures/102/eval", &what_if, Some("rsecret-7a1d"), 200),
        ] {
            let resp = app.clone().oneshot(post_cell(uri, body.clone(), tok));
            assert_eq!(resp.await.unwrap().status().as_u16(), want, "{uri}");
        }
        let resp = app.oneshot(get_with_bearer("/v1/measures", Some("rsecret-7a1d")));
        assert_eq!(resp.await.unwrap().status(), StatusCode::OK);

        let lines = audit_lines(&log);
        let got: Vec<(&str, &str, u64)> = lines
            .iter()
            .map(|l| {
                assert_eq!(l["audit"], "write");
                assert_eq!(l["model"], state.model_label.as_str());
                assert!(l["ts"].as_str().unwrap().ends_with('Z'));
                let s = |k: &str| l[k].as_str().unwrap();
                (s("who"), s("route"), l["status"].as_u64().unwrap())
            })
            .collect();
        assert_eq!(
            got,
            [
                ("w", "POST /v1/measures/100/cells", 200),
                ("w", "POST /measures/100/cells", 400),
                ("r", "POST /v1/measures/100/cells", 403),
                ("unauthenticated", "POST /v1/measures/100/cells", 401),
                ("w", "POST /v1/measures/102/eval", 200),
                ("r", "POST /v1/measures/102/eval", 403),
            ]
        );
        let text = std::fs::read_to_string(&log).unwrap();
        assert!(
            !text.contains("wsecret-9f3c") && !text.contains("rsecret-7a1d"),
            "a secret leaked"
        );
    }

    /// Writes past the rate limit do nothing and are not logged, so the log
    /// grows no faster than the limit, whoever sends them.
    #[tokio::test(start_paused = true)]
    async fn audit_log_skips_writes_over_the_rate_limit() {
        let log = temp_path("audit.log");
        let state = scoped_state(&[
            ("IMPROV_AUDIT_LOG", log.to_str().unwrap()),
            ("IMPROV_RATE_LIMIT", "2"),
        ]);
        let app = app(state);
        let cell = json!({"coord": {"dims": {"2": 20}}, "value": 5.0});
        for (tok, first) in [(None, 401), (Some("wsecret-9f3c"), 200)] {
            for want in [first, first, 429, 429, 429] {
                let r = post_cell("/v1/measures/100/cells", cell.clone(), tok);
                let status = app.clone().oneshot(r).await.unwrap().status();
                assert_eq!(status.as_u16(), want);
            }
        }
        let logged: Vec<u64> = audit_lines(&log)
            .iter()
            .map(|l| l["status"].as_u64().unwrap())
            .collect();
        assert_eq!(logged, [401, 401, 200, 200]);
    }

    // A write that times out is still audited, with its 408.
    #[tokio::test(start_paused = true)]
    async fn audit_log_records_a_timed_out_write() {
        let log = temp_path("audit.log");
        let mut state = AppState::new("unused.db".into(), Auth::Disabled, None);
        let env = [("IMPROV_AUDIT_LOG", log.to_str().unwrap())];
        state.configure(&lookup(&env)).unwrap();
        let state = Arc::new(state);
        let _held = state.write_lock.lock().await;
        let body = json!({"coord": {"dims": {"2": 20}}, "value": 1.0});
        let resp = app(state.clone())
            .oneshot(post_cell("/v1/measures/100/cells", body, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
        let lines = audit_lines(&log);
        assert_eq!(lines.len(), 1);
        assert_eq!(
            (&lines[0]["who"], &lines[0]["status"]),
            (&json!("anonymous"), &json!(408))
        );
    }

    #[test]
    fn audit_lines_and_scheduler_status_keep_their_key_order() {
        // Sorted whatever serde_json's features: what a log parser or a
        // byte-for-byte check of a response sees does not depend on them.
        let path = temp_path("order.log");
        let log = AuditLog::open(path.to_str()).unwrap();
        let mut entry = serde_json::Map::new();
        for k in ["who", "audit", "ts"] {
            entry.insert(k.into(), k.into());
        }
        log.record(&entry.into());
        let line = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            line,
            "{\"audit\":\"audit\",\"ts\":\"ts\",\"who\":\"who\"}\n"
        );
    }

    #[tokio::test]
    async fn scheduler_status_keys_are_sorted() {
        let status = Arc::new(std::sync::Mutex::new(scheduler::SchedulerStatus {
            tick_secs: 5,
            ..Default::default()
        }));
        let state = Arc::new(AppState::new("".into(), Auth::Disabled, Some(status)));
        let caller = Caller {
            name: "t".into(),
            scope: Scope::Read,
        };
        let Ok(Json(v)) = scheduler_status_handler(State(state), Extension(caller)).await else {
            panic!("refused");
        };
        assert_eq!(
            v.to_string(),
            r#"{"enabled":true,"last_error":null,"last_tick_refreshed":[],"tick_secs":5}"#
        );
    }

    #[test]
    fn audit_log_sinks() {
        let entry = json!({"audit": "write"});
        AuditLog::Stderr.record(&entry);
        AuditLog::open(None).unwrap().record(&entry);
        // A failing write falls back to stderr instead of losing the entry.
        #[cfg(target_os = "linux")]
        AuditLog::open(Some("/dev/full")).unwrap().record(&entry);
    }

    /// `(method, path, scope)` for every operation in `docs/openapi.json`.
    fn openapi_ops() -> Vec<(String, String, String)> {
        let doc: JsonValue = serde_json::from_str(OPENAPI).unwrap();
        let mut ops = Vec::new();
        for (path, item) in doc["paths"].as_object().unwrap() {
            for (method, op) in item.as_object().unwrap() {
                let scope = op["x-improv-scope"].as_str().unwrap_or("?").to_string();
                ops.push((method.clone(), path.clone(), scope));
            }
        }
        ops.sort();
        ops
    }

    // The document and the router agree on every method, path and scope.
    #[test]
    fn openapi_matches_routes() {
        let mut want: Vec<(String, String, String)> = routes()
            .into_iter()
            .map(|(m, p, scope, _)| {
                let p = format!("/v1{p}");
                (m.to_string(), p, format!("{scope:?}").to_lowercase())
            })
            .collect();
        want.sort();
        assert_eq!(openapi_ops(), want, "docs/openapi.json is out of date");
        // GET /v1/model dumps the internal Model (the J2 problem): it stays
        // outside the /v1 promise until it returns a documented shape.
        let doc: serde_json::Value = serde_json::from_str(OPENAPI).unwrap();
        let unstable: Vec<&str> = doc["paths"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(_, ops)| {
                ops.as_object()
                    .unwrap()
                    .values()
                    .any(|o| o["x-improv-unstable"] == true)
            })
            .map(|(p, _)| p.as_str())
            .collect();
        assert_eq!(
            unstable,
            ["/v1/model"],
            "the endpoints outside the /v1 promise"
        );
    }

    #[tokio::test]
    async fn openapi_is_served() {
        let (app, _p) = authed_app("secret");
        for uri in ["/openapi.json", "/v1/openapi.json"] {
            let resp = app.clone().oneshot(get_with_bearer(uri, None)).await;
            let resp = resp.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            assert_eq!(resp.headers()[header::CONTENT_TYPE], "application/json");
            assert_eq!(body_json(resp).await["openapi"], "3.1.0");
        }
    }

    // A request still waiting when REQUEST_TIMEOUT elapses gets 408 (S10).
    #[tokio::test(start_paused = true)]
    async fn request_past_the_deadline_is_408() {
        let state = Arc::new(AppState::new("unused.db".into(), Auth::Disabled, None));
        let _held = state.write_lock.lock().await;
        let body = json!({"coord": {"dims": {"2": 20}}, "value": 1.0});
        let resp = app(state.clone())
            .oneshot(post_cell("/measures/100/cells", body, None))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
    }

    #[tokio::test]
    async fn scheduler_status_reports_a_failing_tick() {
        let status: SharedStatus = Arc::new(std::sync::Mutex::new(scheduler::SchedulerStatus {
            tick_secs: 1,
            ..Default::default()
        }));
        let state = Arc::new(AppState::new(
            "/nonexistent-improv-dir/sched.db".into(),
            Auth::Disabled,
            Some(status.clone()),
        ));
        let handle = scheduler::spawn_scheduler(
            state.clone(),
            Duration::from_millis(10),
            status.clone(),
            Default::default(),
        );
        for _ in 0..500 {
            if status.lock().unwrap().last_error.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        handle.abort();
        let resp = app(state)
            .oneshot(
                Request::get("/scheduler/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let v = body_json(resp).await;
        assert_eq!(v["enabled"], true);
        assert_eq!(v["tick_secs"], 1);
        assert!(v["last_error"].is_string(), "{v}");
    }

    #[tokio::test]
    async fn get_model_returns_the_stored_model() {
        let (app, _p) = seeded_app();
        let resp = app
            .oneshot(Request::get("/model").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            body_json(resp).await["measures"].as_object().unwrap().len(),
            3
        );
    }

    // A formula naming a missing measure is a 500, not a panic; a cell whose
    // coordinate names a missing category/item renders a placeholder name.
    #[tokio::test]
    async fn unresolvable_model_parts_are_reported_not_panicked() {
        let mut m = revenue_model();
        m.add_measure(Measure {
            id: MeasureId(103),
            name: Name("Broken".into()),
            value_type: ValueType::Number,
            categories: vec![CategoryId(1)],
            kind: MeasureKind::Derived(improv_core_model::Formula::new(Expr::Ref(
                MeasureId(999),
                DimensionSpec::default(),
            ))),
            description: None,
            format: None,
        });
        m.set_input(
            MeasureId(100),
            Coordinate::from_pairs([(CategoryId(9), ItemId(99))]),
            Value::Number(1.0),
        );
        let (app, path) = seeded_app();
        Store::open(path.to_str().unwrap())
            .unwrap()
            .save_model(&m)
            .unwrap();

        let get = |uri: &str| Request::get(uri).body(Body::empty()).unwrap();
        let resp = app
            .clone()
            .oneshot(get("/measures/103/values"))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let resp = app
            .clone()
            .oneshot(post_json("/measures/102/eval", "{}".into()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let resp = app
            .clone()
            .oneshot(get("/measures/100/values"))
            .await
            .unwrap();
        let cells = body_json(resp).await;
        assert!(
            cells
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c["coord"] == json!([["category 9", "item 99"]])),
            "{cells}"
        );

        let resp = app
            .oneshot(post_json("/nl/describe", json!({"formula": 5}).to_string()))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}

/// Stage 2 of the access policies: every route under the model's stored
/// Cedar policies.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod policy_tests {
    use super::tests::{revenue_model, temp_path};
    use super::*;
    use axum::body::{to_bytes, Body};
    use axum::http::Request;
    use tower::util::ServiceExt;

    /// Ann may not see item WidgetB (21), measure Price (100), or the
    /// Quantity cell at 2026 x WidgetA; nor edit anything. Ed may edit
    /// Quantity. Root may do everything. Eve is in no policy.
    const POLICIES: &str = r#"
        permit (principal, action in Improv::Action::"Read", resource)
          when { principal in Improv::Group::"staff" };
        forbid (principal == Improv::User::"ann", action in Improv::Action::"Read",
                resource in Improv::Item::"21");
        forbid (principal == Improv::User::"ann", action in Improv::Action::"Read",
                resource in Improv::Measure::"100");
        forbid (principal == Improv::User::"ann", action == Improv::Action::"ReadCell",
                resource in Improv::Item::"11")
          when { resource in Improv::Measure::"101" && resource in Improv::Item::"20" };
        permit (principal == Improv::User::"ed", action == Improv::Action::"EditCell",
                resource in Improv::Measure::"101");
        permit (principal == Improv::User::"root", action, resource);
    "#;
    const GROUPS: &str = r#"{"staff": {"users": ["ann", "ed"]}}"#;

    /// An app over the revenue model with those policies, tokens named
    /// after each user (secret = name + "-s"), and an audit log.
    fn app_with_policies() -> (Router, std::path::PathBuf, std::path::PathBuf) {
        let path = temp_path("pol.db");
        let p = path.to_str().unwrap();
        let mut s = Store::open(p).unwrap();
        s.save_model(&revenue_model()).unwrap();
        improv_policy::Policies::parse(POLICIES, GROUPS).unwrap();
        s.save_policies(Some((POLICIES, GROUPS))).unwrap();
        let tokens = ["ann", "ed", "root", "eve"]
            .iter()
            .map(|n| Token {
                name: n.to_string(),
                scope: Scope::Write,
                secret: format!("{n}-s"),
            })
            .collect();
        let log = temp_path("pol-audit.log");
        let mut st = AppState::new(p.into(), Auth::Tokens(tokens), None);
        st.configure(&|k| (k == "IMPROV_AUDIT_LOG").then(|| log.to_str().unwrap().to_string()))
            .unwrap();
        (app(Arc::new(st)), path, log)
    }

    async fn call(
        app: &Router,
        who: &str,
        m: &str,
        uri: &str,
        body: Option<JsonValue>,
    ) -> (StatusCode, String) {
        let mut b = Request::builder()
            .method(m)
            .uri(uri)
            .header("authorization", format!("Bearer {who}-s"))
            .header("content-type", "application/json");
        if m == "GET" {
            b = b.header("x-improv-session", "t");
        }
        let req = b
            .body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
            .unwrap();
        let resp = app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Every read a client can make, as (method, uri, body).
    fn reads() -> Vec<(&'static str, String, Option<JsonValue>)> {
        let mut out = vec![
            ("GET", "/v1/measures".to_string(), None),
            ("GET", "/v1/structure".to_string(), None),
            ("GET", "/v1/capabilities".to_string(), None),
            (
                "POST",
                "/v1/nl/parse".to_string(),
                Some(json!({"text": "revenue is price times quantity"})),
            ),
        ];
        for m in [100, 101, 102] {
            out.push(("GET", format!("/v1/measures/{m}/values"), None));
            out.push(("POST", format!("/v1/measures/{m}/window"), Some(json!({}))));
        }
        out.push((
            "POST",
            "/v1/measures/102/eval".into(),
            Some(json!({"edits": []})),
        ));
        out
    }

    /// Nothing hidden from ann appears in any answer she gets: not
    /// WidgetB's name or id as an item, not Price, not the hidden cell's
    /// value. Root, with the same requests, sees all of it.
    #[tokio::test]
    async fn hidden_is_absent_from_every_response() {
        let (app, _p, _log) = app_with_policies();
        let mut ann_all = String::new();
        let mut root_all = String::new();
        for (m, uri, body) in reads() {
            let (s, b) = call(&app, "ann", m, &uri, body.clone()).await;
            // A route about a hidden measure is refused as for a missing
            // one (404; 400 for /nl/parse's unknown name).
            let refused = [StatusCode::NOT_FOUND, StatusCode::BAD_REQUEST];
            assert!(s.is_success() || refused.contains(&s), "{m} {uri}: {s} {b}");
            ann_all += &b;
            let (s, b) = call(&app, "root", m, &uri, body).await;
            assert!(s.is_success(), "root {m} {uri}: {s} {b}");
            root_all += &b;
        }
        for hidden in ["WidgetB", "Price"] {
            assert!(root_all.contains(hidden), "root sees {hidden}");
            assert!(!ann_all.contains(hidden), "ann sees {hidden}: {ann_all}");
        }
        // Quantity[2026, WidgetA] = 120 is hidden; Revenue there is not.
        assert!(root_all.contains("120"));
        let (_, q) = call(&app, "ann", "GET", "/v1/measures/101/values", None).await;
        assert!(!q.contains("120") && q.contains("100"), "{q}");
        // Revenue is computed over everything: WidgetA's 2025 value is the
        // full model's (Price 10 x Quantity 100), though Price is hidden.
        let (_, r) = call(&app, "ann", "GET", "/v1/measures/102/values", None).await;
        assert!(r.contains("1000"), "{r}");
        // A hidden name is unknown to /nl/parse, as a name no measure has.
        let parse = |t: &str| Some(json!({ "text": t }));
        let hidden = call(
            &app,
            "ann",
            "POST",
            "/v1/nl/parse",
            parse("revenue is price times quantity"),
        )
        .await;
        let missing = call(
            &app,
            "ann",
            "POST",
            "/v1/nl/parse",
            parse("revenue is zzz times quantity"),
        )
        .await;
        assert_eq!((hidden.0, hidden.1.replace("price", "zzz")), missing);
        // A formula reading a hidden measure is not shown.
        let (_, s) = call(&app, "ann", "GET", "/v1/structure", None).await;
        assert!(!s.contains("formula"), "{s}");
    }

    /// A hidden measure answers every route exactly as one that does not
    /// exist (status and body, with the id swapped), so a refusal says
    /// nothing; so does a hidden cell's edit.
    #[tokio::test]
    async fn a_hidden_thing_is_refused_as_a_missing_one() {
        let (app, _p, _log) = app_with_policies();
        let swap = |b: &str| b.replace("100", "999");
        for (m, uri, body) in [
            ("GET", "/v1/measures/{}/values", None),
            ("POST", "/v1/measures/{}/window", Some(json!({}))),
            ("POST", "/v1/measures/{}/eval", Some(json!({"edits": []}))),
            (
                "POST",
                "/v1/measures/{}/cells",
                Some(json!({"coord": {"dims": {"2": 20}}, "value": 1.0})),
            ),
            ("PUT", "/v1/measures/{}", Some(json!({"name": "X"}))),
            ("DELETE", "/v1/measures/{}", None),
        ] {
            let hidden = call(&app, "ann", m, &uri.replace("{}", "100"), body.clone()).await;
            let missing = call(&app, "ann", m, &uri.replace("{}", "999"), body).await;
            assert_eq!(
                hidden.0, missing.0,
                "{m} {uri}: {} / {}",
                hidden.1, missing.1
            );
            assert_eq!(swap(&hidden.1), missing.1, "{m} {uri}");
        }
        // A cell ed may not see does not exist for him either; one he may
        // see but not edit (Price) answers the same.
        let edit = |dims: JsonValue| json!({"coord": {"dims": dims}, "value": 1.0});
        let what_if = |m: u32, coord: JsonValue| json!({"edits": [{"measure": m, "coord": coord, "value": 1.0}], "persist": true});
        let a = call(
            &app,
            "ed",
            "POST",
            "/v1/measures/100/cells",
            Some(edit(json!({"2": 20}))),
        )
        .await;
        let b = call(
            &app,
            "ed",
            "POST",
            "/v1/measures/999/cells",
            Some(edit(json!({"2": 20}))),
        )
        .await;
        assert_eq!((a.0, swap(&a.1)), b);
        let a = call(
            &app,
            "ed",
            "POST",
            "/v1/measures/102/eval",
            Some(what_if(100, json!([[2, 20]]))),
        )
        .await;
        let b = call(
            &app,
            "ed",
            "POST",
            "/v1/measures/102/eval",
            Some(what_if(999, json!([[2, 20]]))),
        )
        .await;
        assert_eq!((a.0, swap(&a.1)), b);
        // And ed's own edit lands.
        let ok = call(
            &app,
            "ed",
            "POST",
            "/v1/measures/101/cells",
            Some(edit(json!({"1": 10, "2": 20}))),
        )
        .await;
        assert_eq!(ok.0, StatusCode::OK, "{}", ok.1);
    }

    /// Eve is in no policy: every route refuses her, with one answer.
    /// The whole-model dump is refused even to root under policies.
    /// Who may not open the model gets no change stream, which would say
    /// when it changes; an open one ends once the policies say so.
    #[tokio::test]
    async fn the_change_stream_needs_the_right_to_open_the_model() {
        use futures_util::StreamExt;
        let (app, p, _log) = app_with_policies();
        for uri in ["/v1/changes", "/v1/changes?since=1"] {
            // A stream has no end to read to.
            let r = call(&app, "eve", "GET", uri, None);
            let r = tokio::time::timeout(Duration::from_secs(10), r).await;
            let (s, b) = r.expect("refused, not a stream");
            assert_eq!(
                (s, b.as_str()),
                (StatusCode::FORBIDDEN, r#"{"error":"not allowed"}"#)
            );
        }
        let req = Request::get("/v1/changes").header("authorization", "Bearer ann-s");
        let resp = app.oneshot(req.body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut body = resp.into_body().into_data_stream();
        assert!(body.next().await.unwrap().is_ok(), "the first event");
        let root = r#"permit (principal == Improv::User::"root", action, resource);"#;
        Store::open(p.to_str().unwrap())
            .unwrap()
            .save_policies(Some((root, "")))
            .unwrap();
        let next = tokio::time::timeout(Duration::from_secs(10), body.next()).await;
        assert!(matches!(next, Ok(None)), "the stream ended: {next:?}");
    }

    #[tokio::test]
    async fn no_policy_no_model_and_no_dump() {
        let (app, _p, _log) = app_with_policies();
        for (m, uri, body) in reads() {
            let (s, _) = call(&app, "eve", m, &uri, body).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{m} {uri}");
        }
        for who in ["root", "ann"] {
            let (s, b) = call(&app, who, "GET", "/v1/model", None).await;
            assert_eq!(s, StatusCode::FORBIDDEN, "{who}");
            assert!(b.contains("access policies"), "{b}");
        }
    }

    /// Capabilities say what each may do; ann edits nothing, ed edits
    /// Quantity's cells, root everything.
    #[tokio::test]
    async fn capabilities_follow_the_policies() {
        let (app, _p, _log) = app_with_policies();
        let caps = |who: &'static str| {
            let app = app.clone();
            async move {
                let (s, b) = call(&app, who, "GET", "/v1/capabilities", None).await;
                assert_eq!(s, StatusCode::OK, "{who}: {b}");
                serde_json::from_str::<JsonValue>(&b).unwrap()
            }
        };
        let ann = caps("ann").await;
        assert_eq!(ann["restricted"], true);
        assert_eq!(ann["admin"], false);
        let ids: Vec<u64> = ann["measures"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_u64().unwrap())
            .collect();
        assert_eq!(ids, [101, 102], "Price is hidden");
        assert!(ann["measures"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["cells"] == "none"));
        let ed = caps("ed").await;
        let q = ed["measures"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == 101)
            .unwrap()
            .clone();
        assert_eq!(q["cells"], "all");
        let root = caps("root").await;
        assert_eq!(root["admin"], true);
        assert_eq!(root["edit_items"].as_array().unwrap().len(), 4);
        let r = root["measures"].as_array().unwrap();
        assert_eq!(
            r.iter().find(|m| m["id"] == 102).unwrap()["cells"],
            "none",
            "derived"
        );
    }

    /// A refused write is audited with who tried and its status, as an
    /// allowed one is.
    #[tokio::test]
    async fn denied_writes_are_audited() {
        let (app, _p, log) = app_with_policies();
        let cell = json!({"coord": {"dims": {"1": 10, "2": 20}}, "value": 2.0});
        let (s, _) = call(
            &app,
            "ann",
            "POST",
            "/v1/measures/101/cells",
            Some(cell.clone()),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = call(
            &app,
            "ann",
            "POST",
            "/v1/cells",
            Some(json!({"edits": [{"measure": 101, "at": [[1, 10], [2, 20]], "value": 2.0}]})),
        )
        .await;
        assert_eq!(s, StatusCode::NOT_FOUND);
        let (s, _) = call(&app, "ed", "POST", "/v1/measures/101/cells", Some(cell)).await;
        assert_eq!(s, StatusCode::OK);
        let lines: Vec<JsonValue> = std::fs::read_to_string(&log)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let got: Vec<(String, u64)> = lines
            .iter()
            .map(|l| {
                (
                    l["who"].as_str().unwrap().to_string(),
                    l["status"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("ann".to_string(), 404),
                ("ann".into(), 404),
                ("ed".into(), 200)
            ]
        );
    }

    /// A policy change by another writer (the CLI) is seen by the next
    /// request, on the GUI routes and the older ones alike.
    #[tokio::test]
    async fn a_policy_change_is_seen_at_once_on_every_route() {
        let (app, p, _log) = app_with_policies();
        let sees = |who: &'static str, uri: &'static str| {
            let app = app.clone();
            async move { call(&app, who, "GET", uri, None).await.0 == StatusCode::OK }
        };
        assert!(!sees("eve", "/v1/measures").await && !sees("eve", "/v1/structure").await);
        let all = r#"permit (principal, action, resource);"#;
        Store::open(p.to_str().unwrap())
            .unwrap()
            .save_policies(Some((all, "")))
            .unwrap();
        assert!(sees("eve", "/v1/measures").await && sees("eve", "/v1/structure").await);
        Store::open(p.to_str().unwrap())
            .unwrap()
            .save_policies(None)
            .unwrap();
        assert!(
            sees("eve", "/v1/model").await,
            "no policies: the dump is back"
        );
    }
}
