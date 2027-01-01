//! Hosted refresh scheduler: a background tokio task mirroring the CLI's
//! standalone `improv serve-refresh` daemon (`crates/cli/src/main.rs`,
//! `cmd_serve_refresh`), but running in-process alongside the API instead of
//! as a separate process.
//!
//! # Scope decision: CALL measures only, not SQL
//!
//! The CLI daemon refreshes two measure kinds: external-function (`CALL`)
//! measures via [`improv_engine::external::refresh_external_measure`], and
//! SQL-sourced measures via `improv_storage_sql::refresh_sql_measure`, the
//! latter needing a *source connection* (a `rusqlite::Connection` opened from
//! an optional `source.sqlite` CLI argument). The hosted server has no
//! per-request or per-server notion of a SQL source connection string —
//! `improv_core_model::SqlSource` (the model's SQL-measure metadata) carries
//! only the query/column mapping, not a connection string, so inventing one
//! here would be scope creep the model doesn't support. The hosted scheduler
//! therefore refreshes only `CALL` (external-function) measures
//! automatically; SQL-sourced measures still need `improv serve-refresh
//! <db> <source.sqlite>` or a manual refresh path.
//!
//! # Consent: off by default, allowlisted functions only
//!
//! Refreshing a `CALL` measure executes code stored *in the model*, so serving
//! a shared model must not run it implicitly. The scheduler only starts when
//! `IMPROV_SCHEDULER=1`, and then only runs functions whose
//! [`fn_digest`] (`sha256(name + "\0" + body)`, lowercase hex) is listed, one
//! per line, in the file named by `IMPROV_EXTFN_ALLOW`. Anything else is
//! skipped with a logged warning.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use improv_core_model::{MeasureId, Model, RefreshPolicy};
use improv_store::Store;

use crate::AppState;

/// How long a measure whose refresh failed is left alone before the next try.
const RETRY_SECS: u64 = 60;

/// Snapshot of the scheduler's last tick, for the `/scheduler/status` route.
#[derive(Clone, Default)]
pub struct SchedulerStatus {
    pub tick_secs: u64,
    /// Ids of measures refreshed on the most recent tick (empty if none were
    /// due, or if the tick errored before refreshing anything).
    pub last_tick_refreshed: Vec<u32>,
    /// Why the most recent tick failed, or else the measures whose last
    /// refresh did, each until it is refreshed.
    pub last_error: Option<String>,
}

/// What the scheduler remembers of its refreshes.  Times are in whole
/// seconds since it started.
#[derive(Default)]
struct Runs {
    last: HashMap<MeasureId, u64>,
    failed: Failed,
}

/// The measures whose last refresh failed: when, and why.
type Failed = BTreeMap<MeasureId, (u64, String)>;

impl Runs {
    fn error(&self) -> Option<String> {
        let said: Vec<String> = (self.failed.iter())
            .map(|(m, (_, e))| format!("measure {}: {e}", m.0))
            .collect();
        (!said.is_empty()).then(|| said.join("; "))
    }
}

pub type SharedStatus = Arc<Mutex<SchedulerStatus>>;

/// Operator allowlist of external-function digests (see [`fn_digest`]).
pub type Allowlist = Arc<HashSet<String>>;

/// `IMPROV_SCHEDULER` value -> enabled? Only an explicit `1` turns it on.
pub fn scheduler_enabled(env: Option<&str>) -> bool {
    env.map(str::trim) == Some("1")
}

/// `sha256(name + "\0" + body)` as lowercase hex: the allowlist key.
pub fn fn_digest(name: &str, body: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(name.as_bytes());
    h.update([0u8]);
    h.update(body.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

/// Parse an allowlist file: one hex digest per line; blank lines and `#`
/// comments ignored; case-insensitive.
pub fn parse_allowlist(text: &str) -> HashSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Spawn the background refresh loop: every `tick`, reload the model, refresh
/// any due `CALL` measures, and save if anything changed. Never panics or
/// exits on a tick error — it logs (`eprintln!`, matching the CLI daemon's
/// style) and tries again next tick.
pub fn spawn_scheduler(
    state: Arc<AppState>,
    tick: Duration,
    status: SharedStatus,
    allow: Allowlist,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let start = Instant::now();
        let mut runs = Runs::default();
        eprintln!(
            "scheduler: refreshing due CALL measures every {}s",
            tick.as_secs()
        );
        loop {
            tokio::time::sleep(tick).await;
            match tick_once(&state, &allow, &mut runs, start.elapsed().as_secs()).await {
                Ok(refreshed) => {
                    if let Ok(mut s) = status.lock() {
                        s.last_tick_refreshed = refreshed.iter().map(|m| m.0).collect();
                        s.last_error = runs.error();
                    }
                }
                Err(e) => {
                    eprintln!("scheduler: tick error (continuing): {e}");
                    if let Ok(mut s) = status.lock() {
                        s.last_tick_refreshed.clear();
                        s.last_error = Some(e);
                    }
                }
            }
        }
    })
}

/// One scheduler tick: refresh the due CALL measures and save them. Returns
/// the ids refreshed; `runs` has the failures. All I/O runs on a blocking
/// thread, matching the request handlers' `spawn_blocking` pattern.
async fn tick_once(
    state: &Arc<AppState>,
    allow: &Allowlist,
    runs: &mut Runs,
    now_secs: u64,
) -> Result<Vec<MeasureId>, String> {
    let (st, allow) = (state.clone(), allow.clone());
    let (last, failed) = (runs.last.clone(), runs.failed.clone());
    let refreshed = tokio::task::spawn_blocking(move || {
        let mut store = Store::open(&st.db_path).map_err(|e| e.to_string())?;
        let mut model = store.load_model().map_err(|e| e.to_string())?;
        let (mut refreshed, failed) = refresh_due(&mut model, &allow, &last, failed, now_secs);
        if !refreshed.is_empty() {
            // Same lock as the API writers, but only for the save: a function
            // may take seconds for each cell, and their requests would time
            // out waiting. So one of them may have written meanwhile.
            let _write = st.write_lock.blocking_lock();
            let now = store.tx_high_water().map_err(|e| e.to_string())?;
            if store.loaded_tx() != Some(now) {
                let mut current = store.load_model().map_err(|e| e.to_string())?;
                refreshed.retain(|m| carry_over(&model, &mut current, *m));
                model = current;
            }
            store.save_model(&model).map_err(|e| e.to_string())?;
        }
        Ok::<_, String>((refreshed, failed))
    });
    let (refreshed, failed) = refreshed.await.map_err(|e| format!("task join: {e}"))??;

    for mid in &refreshed {
        runs.last.insert(*mid, now_secs);
    }
    runs.failed = failed;
    Ok(refreshed)
}

/// Refresh the due CALL measures of `model`, in memory. Returns those
/// refreshed, and the failures that stand: `failed` without what is no
/// longer due or went well now, and with what failed now. One that failed
/// less than [`RETRY_SECS`] ago is not tried.
fn refresh_due(
    model: &mut Model,
    allow: &Allowlist,
    last: &HashMap<MeasureId, u64>,
    mut failed: Failed,
    now_secs: u64,
) -> (Vec<MeasureId>, Failed) {
    let policies: HashMap<MeasureId, RefreshPolicy> = model
        .external_calls
        .iter()
        .map(|(id, c)| (*id, c.refresh_policy))
        .collect();
    let mut due = improv_core_model::schedule::due_measures(&policies, now_secs, last);
    failed.retain(|m, _| due.contains(m));
    due.retain(|m| (failed.get(m)).is_none_or(|(at, _)| now_secs >= at + RETRY_SECS));

    // Belt and braces: extfn no longer derives the policy from the
    // model-controlled `pure` flag (S2), but the allowlist digest
    // covers only name + body, so pin it anyway. Restored before save.
    let authored: Vec<(String, bool)> = model
        .external_fns
        .iter_mut()
        .map(|(k, f)| (k.clone(), std::mem::replace(&mut f.pure, true)))
        .collect();

    let mut refreshed = Vec::new();
    for mid in due {
        failed.remove(&mid);
        let allowed = model
            .external_calls
            .get(&mid)
            .and_then(|c| model.external_fns.get(&c.func))
            .is_some_and(|f| allow.contains(&fn_digest(&f.name, &f.body)));
        if !allowed {
            eprintln!(
                "scheduler: WARNING skipping measure {}: its function is not in \
                 the IMPROV_EXTFN_ALLOW allowlist",
                mid.0
            );
            continue;
        }
        match improv_engine::external::refresh_external_measure(
            model,
            improv_engine::external::DEFAULT_TIMEOUT,
            mid,
        ) {
            Ok(n) => {
                eprintln!(
                    "scheduler: [{now_secs}s] refreshed measure {} ({n} cells)",
                    mid.0
                );
                refreshed.push(mid);
            }
            Err(e) => {
                // One measure's refresh failing must not stop the
                // others, nor crash the tick: log and continue.
                eprintln!("scheduler: measure {} refresh failed: {e}", mid.0);
                failed.insert(mid, (now_secs, e.to_string()));
            }
        }
    }
    for (k, pure) in authored {
        if let Some(f) = model.external_fns.get_mut(&k) {
            f.pure = pure;
        }
    }
    (refreshed, failed)
}

/// Put the cells that measure `mid` was refreshed to in `from` into `to`, the
/// model as another writer left it since. False, and nothing done, when
/// `mid` is no longer the same call over the same categories.
fn carry_over(from: &Model, to: &mut Model, mid: MeasureId) -> bool {
    let call = |m: &Model| {
        let c = m.external_calls.get(&mid)?;
        let over = m.measures.get(&mid)?.categories.clone();
        Some((c.clone(), m.external_fns.get(&c.func).cloned(), over))
    };
    if call(from).is_none() || call(from) != call(to) {
        return false;
    }
    to.inputs.retain(|(m, _), _| *m != mid);
    for ((m, at), v) in from.inputs.iter().filter(|((m, _), _)| *m == mid) {
        if at.dims.values().all(|i| to.items.contains_key(i)) {
            to.inputs.insert((*m, at.clone()), v.clone());
        }
    }
    true
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use improv_core_model::{
        CategoryId, ExternalFn, ItemId, Language, Measure, MeasureKind, Model, Name, Value,
        ValueType,
    };
    use improv_store::Store;

    fn python_available() -> bool {
        // python3 must run through the host sandbox: Restricted fails closed
        // without a working bwrap, and the test then skips.
        let probe = ExternalFn {
            name: "probe".into(),
            language: Language::Python,
            body: "result = 1".into(),
            arg_types: vec![],
            return_type: ValueType::Number,
            pure: true,
        };
        improv_extfn::eval(&probe, &[], std::time::Duration::from_secs(5)).is_ok()
    }

    fn temp_db_path(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("improv-sched-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!(
            "{tag}-{}.db",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        path
    }

    // A model with one input measure `X` and a `CALL(double, X)` measure `H`
    // with the given refresh policy.
    fn call_model(policy: RefreshPolicy) -> Model {
        let mut m = Model::new();
        let product = CategoryId(2);
        m.add_category(product, "Product");
        m.add_item(ItemId(20), product, "A");
        m.add_measure(Measure {
            id: MeasureId(100),
            name: Name("X".into()),
            value_type: ValueType::Number,
            categories: vec![product],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.set_input(
            MeasureId(100),
            improv_core_model::Coordinate::from_pairs([(product, ItemId(20))]),
            Value::Number(3.0),
        );
        m.add_measure(Measure {
            id: MeasureId(200),
            name: Name("H".into()),
            value_type: ValueType::Number,
            categories: vec![product],
            kind: MeasureKind::Input, // populated by refresh, like a CALL measure
            description: None,
            format: None,
        });
        m.external_fns.insert(
            "double".into(),
            ExternalFn {
                name: "double".into(),
                language: Language::Python,
                body: "result = args[0] * 2".into(),
                arg_types: vec![ValueType::Number],
                return_type: ValueType::Number,
                pure: true,
            },
        );
        m.external_calls.insert(
            MeasureId(200),
            improv_core_model::ExternalCall {
                func: "double".into(),
                arg_measures: vec![MeasureId(100)],
                refresh_policy: policy,
            },
        );
        m
    }

    fn app_state(db_path: &str) -> Arc<AppState> {
        Arc::new(AppState::new(
            db_path.to_string(),
            crate::Auth::Disabled,
            None,
        ))
    }

    // The scheduler actually runs: a due CALL measure gets refreshed and the
    // written cells land on disk.
    #[tokio::test]
    async fn scheduler_refreshes_due_call_measure() {
        if !python_available() {
            println!("skipped: python3 not found");
            return;
        }
        let path = temp_db_path("due");
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        store
            .save_model(&call_model(RefreshPolicy::Interval { secs: 0 }))
            .unwrap();

        let state = app_state(path.to_str().unwrap());
        let status: SharedStatus = Arc::new(Mutex::new(SchedulerStatus {
            tick_secs: 0,
            ..Default::default()
        }));
        let f = &call_model(RefreshPolicy::Manual).external_fns["double"];
        let allow: Allowlist = Arc::new(HashSet::from([fn_digest(&f.name, &f.body)]));
        let handle = spawn_scheduler(state, Duration::from_millis(50), status.clone(), allow);

        // Give it a few ticks to run; python3 subprocess startup can take a
        // while under load, so poll instead of a single fixed sleep.
        let mut refreshed_val = None;
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let mut probe = Store::open(path.to_str().unwrap()).unwrap();
            let model = probe.load_model().unwrap();
            let coord = improv_core_model::Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
            if let Some(v) = model.input(MeasureId(200), &coord) {
                refreshed_val = Some(v.clone());
                break;
            }
        }
        // The status update happens right after the disk write, in the same
        // task but a separate poll; give it a moment to land.
        let mut saw_status = false;
        for _ in 0..20 {
            if status.lock().unwrap().last_tick_refreshed.contains(&200) {
                saw_status = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        handle.abort();

        assert_eq!(
            refreshed_val,
            Some(Value::Number(6.0)),
            "scheduler should have refreshed H = double(X) = 6"
        );
        assert!(saw_status, "status should report the refreshed measure");
    }

    // A tick with no due measures (Manual policy) is a no-op: it must not
    // error, and must not commit a transaction (unchanged tx high-water).
    #[tokio::test]
    async fn no_due_measures_is_a_noop() {
        let path = temp_db_path("noop");
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        store
            .save_model(&call_model(RefreshPolicy::Manual))
            .unwrap();
        // The store's transaction high-water, not the file mtime: opening a
        // Mentat >= 1.11 store touches the file (WAL checkpoint/restart) even
        // for a read, so the mtime no longer says whether anything was written.
        let tx_before = store.tx_high_water().unwrap();
        drop(store);

        let state = app_state(path.to_str().unwrap());
        let refreshed = tick_once(&state, &Allowlist::default(), &mut Runs::default(), 0)
            .await
            .expect("a no-op tick must not error");
        assert!(refreshed.is_empty());

        let tx_after = Store::open(path.to_str().unwrap())
            .unwrap()
            .tx_high_water()
            .unwrap();
        assert_eq!(
            tx_before, tx_after,
            "a tick that refreshes nothing must not write to the store"
        );
    }

    // A refresh failure (unregistered external function) on one measure must
    // not panic the tick, and the scheduler loop must still be alive and able
    // to run subsequent ticks.
    #[tokio::test]
    async fn refresh_error_does_not_kill_the_loop() {
        let path = temp_db_path("err");
        let mut model = call_model(RefreshPolicy::Interval { secs: 0 });
        // Point the CALL measure at a function that isn't registered.
        model.external_calls.get_mut(&MeasureId(200)).unwrap().func = "nope".into();
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        store.save_model(&model).unwrap();

        let state = app_state(path.to_str().unwrap());
        let status: SharedStatus = Arc::new(Mutex::new(SchedulerStatus::default()));
        let handle = spawn_scheduler(
            state,
            Duration::from_millis(50),
            status,
            Allowlist::default(),
        );

        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            !handle.is_finished(),
            "a per-measure refresh error must not end the scheduler task"
        );
        handle.abort();
    }

    /// A store with [`call_model`]'s H calling a Wasm function that fails
    /// with `body`, and `Good` (201) one that doubles; and the allowlist.
    fn failing_model(tag: &str, body: &str) -> (std::path::PathBuf, Allowlist) {
        let mut m = call_model(RefreshPolicy::OnLoad);
        let mut good = m.measures[&MeasureId(200)].clone();
        (good.id, good.name) = (MeasureId(201), Name("Good".into()));
        m.add_measure(good);
        let twice = "wat:(module (func (export \"improv_call\") (param f64) (result f64) \
                     local.get 0 local.get 0 f64.add))";
        for (id, name, body) in [(200, "double", body), (201, "twice", twice)] {
            let mut f = m.external_fns["double"].clone();
            (f.name, f.language, f.body) = (name.into(), Language::Wasm, body.into());
            m.external_fns.insert(name.into(), f);
            let mut call = m.external_calls[&MeasureId(200)].clone();
            call.func = name.into();
            m.external_calls.insert(MeasureId(id), call);
        }
        let path = temp_db_path(tag);
        Store::open(path.to_str().unwrap())
            .unwrap()
            .save_model(&m)
            .unwrap();
        let listed = m.external_fns.values().map(|f| fn_digest(&f.name, &f.body));
        (path, Arc::new(listed.collect()))
    }

    fn stored(path: &std::path::Path, m: u32) -> Option<Value> {
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        let at = improv_core_model::Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        store
            .load_model()
            .unwrap()
            .input(MeasureId(m), &at)
            .cloned()
    }

    /// A refresh that fails is in the status until it succeeds, does not
    /// stop the others, and is tried again after a minute, not every tick.
    #[tokio::test]
    async fn a_failing_refresh_is_reported_and_waits_a_minute() {
        let (path, allow) = failing_model("failing", "wat:(module)");
        let state = app_state(path.to_str().unwrap());
        let mut runs = Runs::default();
        let tried = |runs: &Runs| runs.failed.get(&MeasureId(200)).map(|(at, _)| *at);
        for (now, refreshed, last_try) in [
            (0, vec![201], 0),
            (5, vec![], 0),
            (59, vec![], 0),
            (60, vec![], 60),
        ] {
            let got = tick_once(&state, &allow, &mut runs, now).await.unwrap();
            assert_eq!(got.iter().map(|m| m.0).collect::<Vec<_>>(), refreshed);
            assert_eq!(tried(&runs), Some(last_try), "at {now} s");
            let error = runs.error().unwrap();
            assert!(
                error.starts_with("measure 200: ") && error.contains("improv_call"),
                "{error}"
            );
        }
        assert_eq!(stored(&path, 201), Some(Value::Number(6.0)));

        // The status route has it too.
        let status: SharedStatus = Default::default();
        let state = Arc::new(AppState::new(
            path.to_str().unwrap().into(),
            crate::Auth::Disabled,
            Some(status.clone()),
        ));
        let handle = spawn_scheduler(state.clone(), Duration::from_millis(20), status, allow);
        let mut said = serde_json::Value::Null;
        for _ in 0..500 {
            use tower::util::ServiceExt;
            let get = axum::http::Request::get("/v1/scheduler/status");
            let get = get.body(axum::body::Body::empty()).unwrap();
            let resp = crate::app(state.clone()).oneshot(get).await.unwrap();
            said = crate::tests::body_json(resp).await["last_error"].clone();
            if !said.is_null() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        handle.abort();
        assert!(said.to_string().contains("measure 200: "), "{said}");

        // Mended, it is refreshed, and the error is gone.
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        let mut m = store.load_model().unwrap();
        m.external_calls.get_mut(&MeasureId(200)).unwrap().func = "twice".into();
        store.save_model(&m).unwrap();
        let f = &m.external_fns["twice"];
        let allow = Arc::new(HashSet::from([fn_digest(&f.name, &f.body)]));
        let state = app_state(path.to_str().unwrap());
        let got = tick_once(&state, &allow, &mut runs, 120).await.unwrap();
        assert_eq!((got, runs.error()), (vec![MeasureId(200)], None));
    }

    /// Edits go through while a function runs, up to its time limit, and the
    /// refresh that ends after them keeps them.
    #[tokio::test]
    async fn edits_do_not_wait_for_a_running_function() {
        use tower::util::ServiceExt;
        let endless = "wat:(module (func (export \"improv_call\") (param f64) (result f64) \
                       (loop br 0) f64.const 0))";
        let (path, allow) = failing_model("endless", endless);
        // The function ends when its fuel does, in 5 s on a slow machine and
        // in less than 1 s on a fast one: time a tenth of that fuel here.
        let m = Store::open(path.to_str().unwrap()).unwrap().load_model();
        let f = &m.unwrap().external_fns["double"];
        let start = Instant::now();
        let limit = improv_engine::external::DEFAULT_TIMEOUT / 10;
        assert!(improv_extfn::eval(f, &[Value::Number(3.0)], limit).is_err());
        let tenth = start.elapsed();
        let state = app_state(path.to_str().unwrap());
        let (st, al) = (state.clone(), allow.clone());
        let tick = tokio::spawn(async move {
            let mut runs = Runs::default();
            let got = tick_once(&st, &al, &mut runs, 0).await.unwrap();
            (got, runs.error())
        });
        tokio::time::sleep(tenth * 3).await;
        for v in [4.0, 5.0] {
            let body = serde_json::json!({"coord": {"dims": {"2": 20}}, "value": v});
            let post = axum::http::Request::post("/v1/measures/100/cells")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(body.to_string()))
                .unwrap();
            let resp = crate::app(state.clone()).oneshot(post).await.unwrap();
            assert_eq!(resp.status(), 200);
        }
        assert!(!tick.is_finished(), "the edits waited for the function");
        let (got, error) = tick.await.unwrap();
        assert_eq!(got, [MeasureId(201)]);
        assert!(error.unwrap().starts_with("measure 200: "));
        // What it was refreshed from is what it was when the tick began.
        assert_eq!(stored(&path, 201), Some(Value::Number(6.0)));
        assert_eq!(stored(&path, 100), Some(Value::Number(5.0)));
    }

    /// What a refresh found is dropped for a measure that is another one by
    /// the time it is saved, and for an item that is gone.
    #[test]
    fn a_refresh_is_carried_over_only_to_the_same_call() {
        let mut from = call_model(RefreshPolicy::OnLoad);
        let h = MeasureId(200);
        let at = improv_core_model::Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        from.set_input(h, at.clone(), Value::Number(6.0));
        let changed = |f: fn(&mut Model)| {
            let mut to = call_model(RefreshPolicy::OnLoad);
            f(&mut to);
            let carried = carry_over(&from, &mut to, MeasureId(200));
            (carried, to.input(MeasureId(200), &at).cloned())
        };
        let six = Some(Value::Number(6.0));
        assert_eq!(changed(|_| ()), (true, six));
        let gone = changed(|m| drop(m.items.remove(&ItemId(20))));
        assert_eq!(gone, (true, None));
        for f in [
            (|m| drop(m.external_calls.remove(&MeasureId(200)))) as fn(&mut Model),
            |m| drop(m.measures.remove(&MeasureId(200))),
            |m| m.external_fns.get_mut("double").unwrap().body = "result = 1".into(),
            |m| m.measures.get_mut(&MeasureId(200)).unwrap().categories = vec![],
        ] {
            assert_eq!(changed(f), (false, None));
        }
    }

    // S1: an unlisted function never runs, even when it is due.
    #[tokio::test]
    async fn unlisted_function_is_skipped() {
        let path = temp_db_path("unlisted");
        let mut store = Store::open(path.to_str().unwrap()).unwrap();
        store
            .save_model(&call_model(RefreshPolicy::Interval { secs: 0 }))
            .unwrap();
        let state = app_state(path.to_str().unwrap());
        let other: Allowlist = Arc::new(HashSet::from([fn_digest("double", "evil")]));
        let refreshed = tick_once(&state, &other, &mut Runs::default(), 0)
            .await
            .unwrap();
        assert!(refreshed.is_empty(), "unlisted function must be skipped");
        let model = Store::open(path.to_str().unwrap())
            .unwrap()
            .load_model()
            .unwrap();
        let coord = improv_core_model::Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        assert!(model.input(MeasureId(200), &coord).is_none());
    }

    #[test]
    fn scheduler_is_off_by_default() {
        assert!(!scheduler_enabled(None));
        assert!(!scheduler_enabled(Some("0")));
        assert!(!scheduler_enabled(Some("true")));
        assert!(scheduler_enabled(Some("1")));
    }

    #[test]
    fn digest_and_allowlist_parse() {
        let d = fn_digest("double", "result = args[0] * 2");
        assert_eq!(d.len(), 64);
        assert_ne!(d, fn_digest("doubl", "eresult = args[0] * 2"));
        let set = parse_allowlist(&format!("# ops\n\n  {}  \n", d.to_uppercase()));
        assert_eq!(set, HashSet::from([d]));
    }
}
