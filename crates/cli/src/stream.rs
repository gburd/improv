//! `improv stream`: input edits on stdin, the cells they change on stdout.
//!
//! Each line applies to a live incremental engine (a delta, not a fresh
//! evaluation), so a shell pipeline can produce edits and consume results
//! as they land: `producer | improv stream model.db Revenue | consumer`.
//! The model is saved while the feed runs, and when it ends for whatever
//! reason: a producer cannot be asked for its lines again.

use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use improv_core_model::{Coordinate, MeasureId, Model, Value};
use improv_engine::session::{Engine, Snapshot};
use improv_store::{Store, StoreError};

use crate::{
    open, parse_pairs, parse_value, render_coord_key, resolve_coord, resolve_measure, settable,
    shown,
};

/// How long an applied edit waits for its save. After
/// [`improv_store::SEEK_SAVE_LIMIT`] edits the save comes sooner.
const SAVE_EVERY: Duration = Duration::from_secs(1);

/// How long after a failed save the next one is tried.
const RETRY_AFTER: Duration = Duration::from_secs(10);

/// How often a quiet feed looks for an interrupt and for a save that is due.
const TICK: Duration = Duration::from_millis(100);

/// How often one save tries again over other programs' saves.
const TRIES: usize = 5;

/// `stream <db> <target-measure>...`. A line that cannot be applied is
/// reported on stderr and skipped.
pub(crate) fn run(db: &str, target_names: &[String]) -> Result<(), String> {
    let mut feed = Feed::open(db, target_names)?;
    let interrupt = catch_interrupts().map_err(|e| e.to_string())?;
    let lines = stdin_lines();
    let mut number = 0;
    let mut failure = None;
    while interrupt.load(Ordering::SeqCst) == 0 && feed.stdout.is_ok() {
        match lines.recv_timeout(TICK) {
            Ok(Ok(line)) => {
                number += 1;
                feed.apply(number, line.trim());
            }
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::InvalidData => {
                number += 1;
                eprintln!("stream: line {number}: {e}");
            }
            Ok(Err(e)) => failure = Some(format!("cannot read the edits: {e}")),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        if feed.save_is_due() {
            let start = Instant::now();
            let mut wait = SAVE_EVERY;
            if let Err(e) = feed.save() {
                eprintln!("stream: not saved yet, trying again: {e}");
                wait = RETRY_AFTER;
            }
            if let Err(e) = feed.catch_up() {
                failure = Some(e);
                break;
            }
            // Saving to a slow store takes at most a tenth of the time.
            feed.due = Instant::now() + wait.max(start.elapsed() * 10);
        }
    }
    feed.save().and(feed.catch_up())?;

    let signal = interrupt.load(Ordering::SeqCst);
    if signal != 0 {
        // End as the interrupt would have ended it, for the shell to see.
        let _ = signal_hook::low_level::emulate_default_handler(signal as i32);
    }
    match feed.stdout {
        // As `quiet_broken_pipe` ends the other commands.
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => std::process::exit(141),
        Err(e) => Err(format!("cannot print the results: {e}")),
        Ok(()) => failure.map_or(Ok(()), Err),
    }
}

/// Catch Ctrl-C and `kill`: the first sets the returned number to the
/// signal's, so the feed can save before it ends; a second ends it at once.
fn catch_interrupts() -> std::io::Result<Arc<AtomicUsize>> {
    use signal_hook::consts::{SIGINT, SIGTERM};
    use signal_hook::flag;
    let caught = Arc::new(AtomicUsize::new(0));
    let again = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        flag::register_conditional_default(signal, again.clone())?;
        flag::register(signal, again.clone())?;
        flag::register_usize(signal, caught.clone(), signal as usize)?;
    }
    Ok(caught)
}

/// Stdin's lines, read on a thread of their own so that a quiet producer
/// holds up neither a save nor an interrupt. Ends with the input, or after
/// an error other than a line that is not UTF-8.
fn stdin_lines() -> mpsc::Receiver<std::io::Result<String>> {
    let (tx, rx) = mpsc::sync_channel(1024);
    std::thread::spawn(move || {
        for line in std::io::stdin().lines() {
            let last = matches!(&line, Err(e) if e.kind() != std::io::ErrorKind::InvalidData);
            if tx.send(line).is_err() || last {
                return;
            }
        }
    });
    rx
}

type CellId = (MeasureId, Coordinate);

/// An applied line that is not in the store yet, and what it set.
struct Unsaved {
    number: usize,
    line: String,
    cell: CellId,
    value: Value,
}

struct Feed {
    db: String,
    store: Store,
    model: Model,
    engine: Engine,
    snapshot: Snapshot,
    targets: Vec<MeasureId>,
    unsaved: Vec<Unsaved>,
    /// When to save `unsaved`, at the earliest.
    due: Instant,
    /// A save replaced `model` with the store's: `engine` is behind it.
    behind: bool,
    /// The first failure to print; [`run`] then ends the feed.
    stdout: std::io::Result<()>,
}

impl Feed {
    fn open(db: &str, target_names: &[String]) -> Result<Feed, String> {
        let mut store = open(db)?;
        let model = store.load_model().map_err(|e| e.to_string())?;
        let targets: Vec<MeasureId> = target_names
            .iter()
            .map(|s| resolve_measure(&model, s))
            .collect::<Result<_, _>>()?;
        for t in &targets {
            let m = &model.measures[t];
            if !m.is_derived() {
                eprintln!(
                    "warning: target measure {} '{}' is an input measure, not derived -- \
                     it will never appear in a recompute snapshot",
                    t.0, m.name
                );
            }
        }
        let (engine, snapshot) = Engine::new(&model, &targets).map_err(|e| e.to_string())?;
        Ok(Feed {
            db: db.into(),
            store,
            model,
            engine,
            snapshot,
            targets,
            unsaved: Vec::new(),
            due: Instant::now(),
            behind: false,
            stdout: Ok(()),
        })
    }

    /// Apply line `number` and print what it changed.
    fn apply(&mut self, number: usize, line: &str) {
        if line.is_empty() || line.starts_with('#') {
            return;
        }
        match apply_line(&mut self.model, &mut self.engine, line) {
            Ok((cell, value, snapshot)) => {
                self.show(snapshot);
                if self.unsaved.is_empty() {
                    self.due = self.due.max(Instant::now() + SAVE_EVERY);
                }
                self.unsaved.push(Unsaved {
                    number,
                    line: line.into(),
                    cell,
                    value,
                });
                if self.unsaved.len() == improv_store::SEEK_SAVE_LIMIT {
                    self.due = Instant::now();
                }
            }
            Err(e) => eprintln!("stream: line {number}: {e}"),
        }
    }

    /// Print the target cells that differ in `snapshot`, and keep it.
    fn show(&mut self, snapshot: Snapshot) {
        let before = std::mem::replace(&mut self.snapshot, snapshot);
        if self.stdout.is_ok() {
            self.stdout = print_diff(&self.model, &self.targets, &before, &self.snapshot);
        }
    }

    fn save_is_due(&self) -> bool {
        !self.unsaved.is_empty() && Instant::now() >= self.due
    }

    /// Save the unsaved lines' cells. Another program's save in between is
    /// kept: the lines are applied again over it. On an error what was not
    /// saved stays unsaved, for the next save. [`Feed::catch_up`] must follow.
    fn save(&mut self) -> Result<(), String> {
        for _ in 0..TRIES {
            if self.unsaved.is_empty() {
                return Ok(());
            }
            let cells: Vec<CellId> = self.unsaved.iter().map(|u| u.cell.clone()).collect();
            match self.store.save_cells(&self.model, &cells) {
                Ok(()) => self.unsaved.clear(),
                Err(StoreError::Conflict(_)) => self.reload()?,
                Err(e) => self.save_one_by_one(e.to_string())?,
            }
        }
        match self.unsaved.is_empty() {
            true => Ok(()),
            false => Err("other programs keep changing the model".into()),
        }
    }

    /// The store refused the unsaved cells together, for `why`: save each
    /// line by itself, so that one it does not take (for a bound table's
    /// constraint, say) costs only itself. When it takes none of them, the
    /// store is what is wrong, and they all stay unsaved.
    fn save_one_by_one(&mut self, why: String) -> Result<(), String> {
        // Waiting for another program's lock once per line would take hours.
        if why.contains("database is locked") {
            return Err(why);
        }
        let lines = std::mem::take(&mut self.unsaved);
        let (total, mut conflict, mut refused) = (lines.len(), false, Vec::new());
        for u in lines {
            self.model
                .set_input(u.cell.0, u.cell.1.clone(), u.value.clone());
            let cell = std::slice::from_ref(&u.cell);
            if let Err(e) = self.store.save_cells(&self.model, cell) {
                conflict |= matches!(e, StoreError::Conflict(_));
                refused.push((u, e));
            }
        }
        if !conflict && refused.len() < total {
            for (u, e) in &refused {
                let (n, line) = (u.number, &u.line);
                eprintln!("stream: line {n}: the store refused '{line}': {e}");
            }
            // The refused values are in the model, and not in the store.
            return self.reload();
        }
        self.unsaved = refused.into_iter().map(|(u, _)| u).collect();
        if conflict {
            return self.reload();
        }
        // A connection that was lost stays lost: go on with a new one.
        if let Ok(mut store) = open(&self.db) {
            store.adopt_save_token(self.store.take_save_token());
            self.store = store;
        }
        Err(why)
    }

    /// Take the store's model and apply the unsaved lines to it again.
    fn reload(&mut self) -> Result<(), String> {
        self.model = self.store.reload_model().map_err(|e| e.to_string())?;
        self.behind = true;
        for mut u in std::mem::take(&mut self.unsaved) {
            match parse_line(&self.model, &u.line) {
                Ok((cell, value)) => {
                    self.model.set_input(cell.0, cell.1.clone(), value);
                    // Its names may mean another cell by now.
                    u.cell = cell;
                    self.unsaved.push(u);
                }
                Err(e) => eprintln!("stream: line {}: {e}", u.number),
            }
        }
        Ok(())
    }

    /// After a save that reloaded the model: compute from it, and print what
    /// that changes. An error (its formulas no longer build) ends the feed.
    fn catch_up(&mut self) -> Result<(), String> {
        if std::mem::take(&mut self.behind) {
            let (engine, snapshot) = Engine::new(&self.model, &self.targets)
                .map_err(|e| format!("another program changed the model: {e}"))?;
            self.engine = engine;
            self.show(snapshot);
        }
        Ok(())
    }
}

/// The input cell a `<measure> <value> [Cat=Item,...]` line sets, and its
/// value. The measure is an id or a name; a scalar one has no coordinate.
fn parse_line(model: &Model, line: &str) -> Result<(CellId, Value), String> {
    // The rest of the line is the coordinate: an item's name may hold spaces.
    let field = |s: &str| -> (String, String) {
        let (first, rest) = s.split_once(char::is_whitespace).unwrap_or((s, ""));
        (first.into(), rest.trim_start().into())
    };
    let (measure, rest) = field(line);
    let (value, at) = field(&rest);
    if value.is_empty() {
        return Err("missing <value>".into());
    }

    let id = resolve_measure(model, &measure)?;
    let value = parse_value(&value, settable(model, id)?)?;
    if value.as_number().is_none() {
        return Err("stream currently supports Number-valued input cells only".into());
    }
    let at = match at.as_str() {
        "" => Coordinate::new(),
        pairs => resolve_coord(model, id, &parse_pairs(pairs)?)?,
    };
    Ok(((id, at), value))
}

/// Apply `line` to `model` and, as one incremental round, to `engine`.
/// Returns the cell it set, its value and the new snapshot.
fn apply_line(
    model: &mut Model,
    engine: &mut Engine,
    line: &str,
) -> Result<(CellId, Value, Snapshot), String> {
    let ((id, at), value) = parse_line(model, line)?;
    let edit = improv_engine::session::Edit {
        measure: id,
        coord: improv_engine::encode_coord(&at),
        value: improv_engine::CellValue::from_model_value(&value),
    };
    let snapshot = engine.apply(vec![edit]).map_err(|e| e.to_string())?;
    model.set_input(id, at.clone(), value.clone());
    Ok(((id, at), value, snapshot))
}

/// Print every cell that changed (or is new) in `targets` between `before` and
/// `after`: one line each, `<measure> <coord> = <value>`. A cell present
/// before but absent after (a retraction with nothing replacing it) is not
/// printed -- `stream` reports new/changed values, not deletions.
fn print_diff(
    model: &Model,
    targets: &[MeasureId],
    before: &Snapshot,
    after: &Snapshot,
) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    let empty = Arc::default();
    for mid in targets {
        let before_m = before.get(mid).unwrap_or(&empty);
        let after_m = after.get(mid).unwrap_or(&empty);
        let mut rows: Vec<(&improv_engine::CoordKey, &improv_engine::CellValue)> = after_m
            .iter()
            .filter(|(k, v)| before_m.get(*k) != Some(*v))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(b.0));
        let name = model
            .measures
            .get(mid)
            .map(|m| m.name.0.clone())
            .unwrap_or_else(|| mid.0.to_string());
        for (key, val) in rows {
            let val = shown(model, *mid, val);
            writeln!(out, "{name} {} = {val}", render_coord_key(model, key))?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::tests::stream_test_model;
    use improv_core_model::{CategoryId, ItemId};

    #[test]
    fn stream_line_applies_incrementally_and_diff_reports_only_changes() {
        let mut model = stream_test_model();
        let (mut engine, snap0) = Engine::new(&model, &[MeasureId(102)]).unwrap();
        // Base Revenue = 10 * 5 = 50.
        let key = improv_engine::encode_coord(&Coordinate::from_pairs([
            (CategoryId(1), ItemId(10)),
            (CategoryId(2), ItemId(20)),
        ]));
        assert_eq!(
            snap0.get(&MeasureId(102)).unwrap().get(&key),
            Some(&improv_engine::CellValue::num(50.0))
        );

        // Price -> 15 by name, no coordinate token needed... but Price DOES have
        // a dimension (Product), so the coordinate is required here.
        let (_, _, snap1) =
            apply_line(&mut model, &mut engine, "Price 15 Product=WidgetA").unwrap();
        assert_eq!(
            snap1.get(&MeasureId(102)).unwrap().get(&key),
            Some(&improv_engine::CellValue::num(75.0)) // 15*5
        );
        // The model's own input cell reflects the edit too (for the eventual save).
        assert_eq!(
            model.input(
                MeasureId(100),
                &Coordinate::from_pairs([(CategoryId(2), ItemId(20))])
            ),
            Some(&Value::Number(15.0))
        );

        // Quantity -> 8 by numeric id.
        let (_, _, snap2) =
            apply_line(&mut model, &mut engine, "101 8 Time=2025,Product=WidgetA").unwrap();
        assert_eq!(
            snap2.get(&MeasureId(102)).unwrap().get(&key),
            Some(&improv_engine::CellValue::num(120.0)) // 15*8
        );

        // The diff between snap1 and snap2 must report exactly the one changed
        // Revenue cell, not the whole snapshot.
        let mid = MeasureId(102);
        let before = snap1.get(&mid).cloned().unwrap_or_default();
        let after = snap2.get(&mid).cloned().unwrap_or_default();
        let changed: Vec<_> = after
            .iter()
            .filter(|(k, v)| before.get(*k) != Some(*v))
            .collect();
        assert_eq!(changed.len(), 1, "exactly one Revenue cell changed");
    }

    #[test]
    fn stream_line_errors_are_clear_not_panics() {
        let mut model = stream_test_model();
        let (mut engine, _) = Engine::new(&model, &[MeasureId(102)]).unwrap();
        assert!(apply_line(&mut model, &mut engine, "").is_err());
        assert!(apply_line(&mut model, &mut engine, "NoSuchMeasure 5").is_err());
        assert!(apply_line(&mut model, &mut engine, "Price notanumber Product=WidgetA").is_err());
        assert!(apply_line(&mut model, &mut engine, "Price").is_err()); // missing value
        assert!(apply_line(&mut model, &mut engine, "Price 15 Product=WidgetA extra").is_err());
        // too many fields
    }
}
