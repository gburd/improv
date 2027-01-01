//! L2: logical-decoding sync, the default `sync_mode`.
//!
//! A background worker (`pg_improv sync`, registered when the library is in
//! `shared_preload_libraries`) reads one logical replication slot per
//! database, `improv_db` (plugin `pgoutput`, publication `improv_db` over
//! the union of every logical-mode model's bound relations; see
//! [`sync_publication`]). Each poll decodes the slot once, routes each
//! committed transaction's changes by relation oid to the models bound
//! there ([`live::route`]), and applies each model's share to its derived
//! results in that model's own worker transaction, which also records the
//! model's progress (`improv.sync_state.confirmed_lsn`). A model skips
//! transactions that ended at or before its own progress, so a crash
//! re-reads and re-applies only what was not recorded (the result writes
//! are idempotent upserts and deletes) and never loses a change.
//!
//! Each model's batch goes to its engine without waiting
//! ([`Engine::submit`]), so the models' engines compute at once, each on its
//! own thread, and the worker writes each model's results as its round
//! ends, in that model's own transaction (the SPI writes stay on the
//! worker's thread, one model at a time). A slow model does not delay the
//! others' results (B1). It keeps one batch in flight, and its next batch
//! waits for that one's results, so it applies its transactions in commit
//! order. The slot is confirmed (`pg_replication_slot_advance`) up to what
//! every model has applied: it stops before the first transaction of a
//! batch still in flight ([`live::slot_hold`]). A model
//! that fails (its `last_error` says why) has dropped its live state, and
//! its retry rebuilds it from its tables, which needs none of the WAL it
//! skipped: a failing model never holds the others' slot back. Retries back
//! off from 0.5 s to 60 s, so a failing model's rebuilds do not stall the
//! others.
//!
//! Slots cannot be created in a transaction that has already written, so
//! `improv.enable_logical` (called by `bind_measure` and
//! `set_sync_mode(…, 'logical')`) only updates the publication and records
//! the intent in `improv.sync_state`; the worker creates the slot at the
//! start of its own fresh transaction.
//!
//! Apply strategy (G1): incremental. The worker keeps, per model, a [`Live`]
//! state: the loaded model and a live [`Engine`] (its own compute thread,
//! which never calls Postgres). Each batch's row changes become input-cell
//! edits ([`live::Mapper`]); the engine recomputes only what they affect and
//! returns the cells that changed ([`Engine::submit`]), and only their
//! rows are written. The worker rebuilds (a full load + compute + diff against
//! the result tables) when there is no live state or the model's
//! `model_version` moved (a structural change such as `define`, checked on
//! every poll, data change or not), and when a batch cannot be applied cell
//! by cell (two rows on one coordinate, or a new item in a category whose
//! item list a formula reads: see [`Engine::serves`]). New dimension values
//! are minted in the worker's transaction. Aggregated bindings keep fold state
//! in the mapper, seeded at each rebuild ([`seed_folds`]). Any error drops
//! the live state, so the next poll rebuilds from the tables.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use improv_core_model::{MeasureId, Model};
use improv_engine::dataflow::EngineError;
use improv_engine::session::{Changes, Engine, MeasureValues, Pending, Snapshot};
use improv_pg_model as pm;
use improv_pg_model::live::{self, Rebuild};
use improv_pg_model::pgoutput::{self, Message};
use pgrx::bgworkers::*;
use pgrx::pg_sys::panic::CaughtError;
use pgrx::prelude::*;
use pgrx::{GucContext, GucFlags, GucRegistry, GucSetting};

use super::{
    bump_version, ensure_table, id32, lock_model, mint, read_results, req, write_results, Res,
    MAX_CELLS,
};

/// `improv.database`: the database the sync worker connects to.
pub(crate) static DATABASE: GucSetting<Option<std::ffi::CString>> =
    GucSetting::<Option<std::ffi::CString>>::new(Some(c"postgres"));
/// `improv.poll_ms`: how often the worker polls the slot.
pub(crate) static POLL_MS: GucSetting<i32> = GucSetting::<i32>::new(200);
/// `improv.max_slot_lag`: past this many MB of WAL behind, the worker
/// drops the slot and rebuilds rather than retain more (0: never).
pub(crate) static MAX_SLOT_LAG: GucSetting<i32> = GucSetting::<i32>::new(4096);
/// `improv.max_changes`: the most decoded changes one poll reads.
pub(crate) static MAX_CHANGES: GucSetting<i32> = GucSetting::<i32>::new(10_000);
/// `improv.max_model_memory`: the most memory (MB) one model's live state
/// (fold state plus engine, as `improv.status` estimates it) may hold in
/// the sync worker (0: no cap).
pub(crate) static MAX_MODEL_MEMORY: GucSetting<i32> = GucSetting::<i32>::new(0);

/// Whether this library was in `shared_preload_libraries`, so a sync worker
/// runs (a backend inherits it from the postmaster's `_PG_init`).
static WORKER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The database's one slot and publication.
pub(crate) const SLOT: &str = "improv_db";

/// Register the L2 GUCs (always) and the worker (only under preload).
pub(crate) fn init() {
    // SAFETY: a plain read of a postmaster global during _PG_init.
    let preload = unsafe { pg_sys::process_shared_preload_libraries_in_progress };
    // `improv.database` picks the worker's database at postmaster start, so
    // it is a Postmaster GUC; Postgres refuses to define one after startup
    // (a FATAL that kills the backend), so a plain `CREATE EXTENSION`
    // without the preload must not register it. There is no worker then
    // either, so nothing reads it.
    if preload {
        GucRegistry::define_string_guc(
            c"improv.database",
            c"Database the pg_improv sync worker connects to.",
            c"The logical-decoding worker serves the Improv models of this one database.",
            &DATABASE,
            GucContext::Postmaster,
            GucFlags::default(),
        );
    }
    GucRegistry::define_int_guc(
        c"improv.poll_ms",
        c"How often the pg_improv sync worker polls its slot, in ms.",
        c"Lower is fresher results; higher is fewer idle wakeups.",
        &POLL_MS,
        10,
        60_000,
        GucContext::Sighup,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"improv.max_slot_lag",
        c"WAL (MB) the sync worker's slot may lag before it is dropped and remade.",
        c"Past it the worker drops the slot and rebuilds each model from its tables, \
          rather than retain more WAL; 0 never drops it. A cap that also holds while the \
          worker is down is max_slot_wal_keep_size.",
        &MAX_SLOT_LAG,
        0,
        i32::MAX,
        GucContext::Sighup,
        GucFlags::UNIT_MB,
    );
    GucRegistry::define_int_guc(
        c"improv.max_changes",
        c"Most decoded changes one poll of the sync worker reads.",
        c"Bounds the work (and memory) of one poll.",
        &MAX_CHANGES,
        1,
        i32::MAX,
        GucContext::Sighup,
        GucFlags::default(),
    );
    GucRegistry::define_int_guc(
        c"improv.max_model_memory",
        c"Most memory (MB) one model's live state may hold in the sync worker.",
        c"A model whose fold state plus engine (as improv.status estimates them) would \
          exceed it is refused: the worker logs why, sets its last_error, and retries \
          it with backoff instead of growing until the backend is killed; 0 is no cap.",
        &MAX_MODEL_MEMORY,
        0,
        i32::MAX,
        GucContext::Sighup,
        GucFlags::UNIT_MB,
    );

    if preload {
        WORKER.store(true, std::sync::atomic::Ordering::Relaxed);
        BackgroundWorkerBuilder::new("pg_improv sync")
            .set_function("improv_worker_main")
            .set_library("pg_improv")
            .set_argument(0i32.into_datum())
            .enable_spi_access()
            .set_start_time(BgWorkerStartTime::RecoveryFinished)
            .set_restart_time(Some(Duration::from_secs(5)))
            .load();
    }
}

extension_sql!(
    r#"
CREATE TABLE improv.sync_state (
    model_id        bigint PRIMARY KEY REFERENCES improv.model(id) ON DELETE CASCADE,
    slot            text NOT NULL,
    publication     text NOT NULL,
    confirmed_lsn   pg_lsn,
    last_applied_at timestamptz,
    rows_applied    bigint NOT NULL DEFAULT 0,
    last_error      text,
    -- Batches applied incrementally, and full rebuilds, since the slot was
    -- made (the sync worker's work, for improv.status).
    incremental_applies bigint NOT NULL DEFAULT 0,
    rebuilds        bigint NOT NULL DEFAULT 0,
    -- The live state's estimated heap in the worker: the fold state
    -- (aggregated bindings) and the engine plus the model's input cells.
    fold_bytes      bigint,
    engine_bytes    bigint
);
-- Slots no longer used (0.10.0's per-model slots): the worker drops them.
CREATE TABLE improv.slot_to_drop (slot text PRIMARY KEY);
-- A model's sync state is part of it, so a dump keeps it. A restored
-- database has no slot: the worker creates one and resets the row's
-- progress, then catches up with one full recompute.
SELECT pg_catalog.pg_extension_config_dump('improv.sync_state', '');
"#,
    name = "l2_logical",
    requires = ["catalog"]
);

/// The database the sync worker serves when it runs (`improv.database`),
/// or `None` when the library is not preloaded (then no worker runs).
fn served_database() -> Option<String> {
    WORKER
        .load(std::sync::atomic::Ordering::Relaxed)
        .then(|| DATABASE.get())
        .flatten()
        .and_then(|c| c.into_string().ok())
}

/// Refuse logical mode for `model` in a database no sync worker serves:
/// the model would report logical mode and never follow its tables.
/// Without the preload there is no worker at all, and logical models
/// update only through `recalc` (documented), so that is not refused.
pub(crate) fn check_served(model: &str) -> Res<()> {
    // The pg_test cluster's worker serves `postgres` (pgrx drops and
    // recreates its own test database), and the tests' models are logical.
    if cfg!(feature = "pg_test") {
        return Ok(());
    }
    let Some(db) = served_database() else {
        return Ok(());
    };
    let here = Spi::get_one::<String>("SELECT current_database()::text")?.unwrap_or_default();
    if here == db {
        return Ok(());
    }
    pgrx::pg_sys::panic::ErrorReport::new(
        PgSqlErrorCode::ERRCODE_OBJECT_NOT_IN_PREREQUISITE_STATE,
        format!(
            "logical sync of model {model:?} needs the sync worker, which serves database \
             {db:?}, not {here:?}"
        ),
        "improv logical sync",
    )
    .set_hint(
        "Set improv.database to this database and restart Postgres, or use \
         improv.set_sync_mode(model, 'commit'), 'trigger' or 'manual' here.",
    )
    .report(PgLogLevel::ERROR);
    unreachable!("an ERROR does not return")
}

/// Ensure model `model` can be synced by logical decoding: give PK-less
/// bound relations `REPLICA IDENTITY FULL`, add them to the database's
/// publication `improv_db` ([`sync_publication`]), and record the model in
/// `improv.sync_state`. Idempotent. The worker creates the slot.
#[pg_extern(security_invoker)]
fn enable_logical(model: &str) -> Res<()> {
    lock_publication()?;
    let (mid, name) = lock_model(model)?;
    enable(mid, &name)
}

pub(crate) fn enable(mid: i64, _name: &str) -> Res<()> {
    // Before publishing: Postgres rejects UPDATE/DELETE on a published table
    // that has no replica identity.
    ensure_replica_identity(mid)?;
    Spi::run_with_args(
        "INSERT INTO improv.sync_state (model_id, slot, publication) VALUES ($1, $2, $2) \
         ON CONFLICT (model_id) DO NOTHING",
        &[mid.into(), SLOT.into()],
    )?;
    // The publication is the extension's: a model's owner need not own it.
    super::owner::as_catalog(sync_publication)
}

/// Undo [`enable`]: forget the model's sync state and take relations no
/// other logical-mode model binds out of the publication.
pub(crate) fn disable(mid: i64, _name: &str) -> Res<()> {
    Spi::run_with_args(
        "DELETE FROM improv.sync_state WHERE model_id = $1",
        &[mid.into()],
    )?;
    super::owner::as_catalog(sync_publication)?;
    bump_version(mid)
}

/// Serialize publication changes: two sessions' SET TABLE must not interleave
/// with each other's catalog reads.  SET TABLE locks every published table,
/// so a change that locks a table or a model itself takes this lock first
/// ([`super::trigger::lock_tables`]).
pub(crate) fn lock_publication() -> Res<()> {
    Ok(Spi::run(
        "SELECT pg_advisory_xact_lock(hashtext('improv.sync_publication'))",
    )?)
}

/// Set the publication `improv_db` to the union of the relations bound by
/// every logical-mode model with sync state (creating it when missing), so
/// one slot carries every model's changes. Run by `bind_measure`,
/// `drop_measure`, `set_sync_mode` and `drop_model`; idempotent, and
/// callable by hand to repair the publication.
#[pg_extern(security_invoker)]
fn sync_publication() -> Res<()> {
    lock_publication()?;
    let rels: Vec<String> = Spi::connect(|c| -> Res<_> {
        c.select(
            // pg_class leaves out a dropped table, whose regclass prints as a
            // number: no table name, so it would fail every model's change.
            "SELECT DISTINCT b.rel::text FROM improv.binding b \
             JOIN pg_class c ON c.oid = b.rel \
             JOIN improv.model m ON m.id = b.model_id \
             JOIN improv.sync_state s ON s.model_id = m.id \
             WHERE m.sync_mode = 'logical' ORDER BY 1",
            None,
            &[],
        )?
        .map(|r| req(&r, 1))
        .collect()
    })?;
    let exists = Spi::get_one_with_args::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_publication WHERE pubname = $1)",
        &[SLOT.into()],
    )? == Some(true);
    let q = pm::quote_ident(SLOT);
    // A partition's changes are published as its root's, the relation the
    // models bind (and route by), in the root's column layout.
    // shortcut: a model that binds a partition directly misses its changes
    // while another logical model binds the root; bind the root instead.
    let via_root = "WITH (publish_via_partition_root = true)";
    match (exists, rels.is_empty()) {
        (false, true) => Spi::run(&format!("CREATE PUBLICATION {q} {via_root}"))?,
        (false, false) => Spi::run(&format!(
            "CREATE PUBLICATION {q} FOR TABLE {} {via_root}",
            rels.join(", ")
        ))?,
        // `SET TABLE` with an empty list is a syntax error.
        (true, true) => {
            let have: Vec<String> = Spi::connect(|c| -> Res<_> {
                c.select(
                    "SELECT format('%I.%I', schemaname, tablename) FROM pg_publication_tables \
                     WHERE pubname = $1",
                    None,
                    &[SLOT.into()],
                )?
                .map(|r| req(&r, 1))
                .collect()
            })?;
            if !have.is_empty() {
                Spi::run(&format!(
                    "ALTER PUBLICATION {q} DROP TABLE {}",
                    have.join(", ")
                ))?;
            }
        }
        (true, false) => Spi::run(&format!(
            "ALTER PUBLICATION {q} SET TABLE {}",
            rels.join(", ")
        ))?,
    }
    // An improv_db made without it (no release did: 0.11.0 made the first),
    // or with it switched off by hand.
    let via = Spi::get_one_with_args::<bool>(
        "SELECT pubviaroot FROM pg_publication WHERE pubname = $1",
        &[SLOT.into()],
    )?;
    if via == Some(false) {
        Spi::run(&format!(
            "ALTER PUBLICATION {q} SET (publish_via_partition_root = true)"
        ))?;
    }
    Ok(())
}

/// Give every bound relation without a primary key, and every relation an
/// aggregated binding reads (its folds need the old row's value),
/// `REPLICA IDENTITY FULL`, so its updated and deleted rows carry the old
/// values. The caller must not hold the table open (see `bind_measure`).
///
/// Each partition of a bound partitioned table too: a partition's old row
/// is sent by its own replica identity (which `ALTER TABLE` on the root does
/// not set), and Postgres refuses an UPDATE or DELETE of a published
/// partition that has none.
fn ensure_replica_identity(mid: i64) -> Res<()> {
    let rels: Vec<String> = Spi::connect(|c| -> Res<_> {
        c.select(
            &format!(
                "{TREE} SELECT DISTINCT c.oid::regclass::text FROM tree t \
                 JOIN pg_class c ON c.oid = t.rel \
                 WHERE c.relkind IN ('r', 'p') AND c.relreplident <> 'f' AND (NOT EXISTS ( \
                   SELECT 1 FROM pg_index i WHERE i.indrelid = c.oid AND i.indisprimary) \
                   OR EXISTS (SELECT 1 FROM improv.binding b WHERE b.model_id = $1 \
                     AND b.rel = t.root AND b.agg IS NOT NULL)) \
                 ORDER BY 1"
            ),
            None,
            &[mid.into()],
        )?
        .map(|r| req(&r, 1))
        .collect()
    })?;
    for rel in rels {
        Spi::run(&format!("ALTER TABLE {rel} REPLICA IDENTITY FULL"))?;
    }
    Ok(())
}

/// `tree(root, rel)`: model `$1`'s bound relations (`root`) and every
/// partition (or inheritance child) below them, read from `pg_inherits`
/// without the locks `pg_partition_tree` takes on every partition.
const TREE: &str = "WITH RECURSIVE tree(root, rel) AS ( \
       SELECT DISTINCT b.rel::oid, b.rel::oid FROM improv.binding b WHERE b.model_id = $1 \
     UNION \
       SELECT t.root, i.inhrelid FROM pg_inherits i JOIN tree t ON i.inhparent = t.rel)";

/// One row of `improv.status` (see [`status`] for the column names).
type StatusRow = (
    String,
    Option<String>,
    Option<i64>,
    Option<String>,
    Option<pgrx::datum::TimestampWithTimeZone>,
    Option<i64>,
    Option<String>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// How model `model`'s results are kept current, and (in logical mode) how
/// far the worker is behind: `lag_bytes` is the WAL between the current
/// insert position and the shared slot's confirmed position (a failing
/// model does not hold the slot: see `last_error`). `incremental_applies`
/// counts the batches the worker applied to its live engine, `rebuilds`
/// the full loads (the first catch-up, structural changes, and batches it
/// could not apply incrementally). `fold_bytes` and `engine_bytes` estimate
/// the memory the model's live state holds in the worker (its aggregated
/// bindings' fold state; its engine and input cells), as of its last apply;
/// NULL when it holds none.
// The `name!` tuple must be spelled inline: pgrx cannot derive SQL through
// a type alias, so clippy's type-complexity suggestion does not apply.
#[allow(clippy::type_complexity)]
#[pg_extern(security_invoker)]
fn status(
    model: &str,
) -> TableIterator<
    'static,
    (
        name!(sync_mode, String),
        name!(slot, Option<String>),
        name!(lag_bytes, Option<i64>),
        name!(confirmed_lsn, Option<String>),
        name!(last_applied_at, Option<pgrx::datum::TimestampWithTimeZone>),
        name!(rows_applied, Option<i64>),
        name!(last_error, Option<String>),
        name!(incremental_applies, Option<i64>),
        name!(rebuilds, Option<i64>),
        name!(fold_bytes, Option<i64>),
        name!(engine_bytes, Option<i64>),
    ),
> {
    // pgrx 0.17 cannot generate SQL for a `Result<TableIterator>`.
    match status_row(model) {
        Ok(row) => TableIterator::once(row),
        Err(e) => error!("{e}"),
    }
}

fn status_row(model: &str) -> Res<StatusRow> {
    // pg_stat_activity shows the worker's backend_type only to members of
    // its role (the bootstrap superuser) and pg_read_all_stats: read it as
    // the extension, so a builder's status does not report it missing.
    // (Read-only SPI: `get_one` assigns an xid, which a standby refuses.)
    let running = super::owner::as_catalog(|| {
        Spi::connect(|c| -> Res<bool> {
            let t = c.select(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity \
                 WHERE backend_type = 'pg_improv sync')",
                None,
                &[],
            )?;
            Ok(t.first().get::<bool>(1)? == Some(true))
        })
    })?;
    // As the caller, who needs SELECT on both tables to ask at all.
    let mid = Spi::connect(|c| -> Res<Option<i64>> {
        let t = c.select(
            "SELECT m.id FROM improv.model m \
             LEFT JOIN improv.sync_state s ON s.model_id = m.id WHERE m.name = $1",
            None,
            &[model.into()],
        )?;
        Ok(match t.into_iter().next() {
            Some(r) => r.get::<i64>(1)?,
            None => None,
        })
    })?
    .ok_or_else(|| format!("no Improv model named {model:?}"))?;
    // A last_error can quote the bound tables, so only a role that may act as
    // the owner reads it; and with access policies only that role reads the
    // sync state at all, as of the catalog's other rows.
    // SAFETY: a plain read of the backend's current user.
    let me = unsafe { pg_sys::GetUserId() };
    let theirs = super::policy::may_act_as(me, super::policy::owner_of(mid)?)?;
    let open = super::policy::unrestricted(mid)?;
    let read = |c: &pgrx::spi::SpiClient<'_>| -> Res<_> {
        let t = c.select(
            &format!(
                "SELECT m.sync_mode, s.slot, \
                    (CASE WHEN pg_is_in_recovery() THEN pg_last_wal_replay_lsn() \
                          ELSE pg_current_wal_lsn() END - r.confirmed_flush_lsn)::int8, \
                    r.confirmed_flush_lsn::text, s.last_applied_at, s.rows_applied, \
                    coalesce(CASE WHEN $4 AND EXISTS (SELECT 1 FROM improv.binding b WHERE b.model_id = m.id \
                          AND NOT EXISTS (SELECT 1 FROM pg_class c WHERE c.oid = b.rel)) THEN \
                      'a table bound to this model was dropped: drop its measure \
                       (improv.drop_measure) or the model (improv.drop_model)' END, \
                    CASE WHEN $4 AND m.sync_mode <> 'manual' AND EXISTS (SELECT 1 FROM improv.binding b \
                          JOIN pg_class c ON c.oid = b.rel JOIN pg_inherits i ON i.inhparent = c.oid \
                          WHERE b.model_id = m.id AND c.relkind = 'r') THEN \
                      'a bound table has inheritance children, whose changes this mode misses: \
                       use manual mode and improv.recalc, or partition the table' END, \
                    CASE WHEN r.wal_status = 'lost' THEN \
                      'the slot ' || s.slot || ' is invalidated (the WAL it held is gone): \
                       the sync worker makes a new one and rebuilds every model' END, \
                    CASE WHEN m.sync_mode = 'logical' AND $2::text IS DISTINCT FROM \
                               current_database()::text THEN \
                      'no sync worker serves this database (improv.database = ' \
                      || coalesce($2, 'unset: pg_improv is not preloaded') || ')' END, \
                    CASE WHEN m.sync_mode = 'logical' THEN (SELECT \
                      'the sync worker waits for session ' || r.pid || ', which restored a dump \
                       here, to end' FROM ({RESTORING}) r) END, \
                    CASE WHEN m.sync_mode = 'logical' AND NOT $3 AND NOT pg_is_in_recovery() \
                          AND pg_postmaster_start_time() < now() - interval '10 s' THEN \
                      'the sync worker is not running: if the server log says \"too many \
                       background workers\", raise max_worker_processes (now ' \
                      || current_setting('max_worker_processes') || ') and restart' END, \
                    CASE WHEN $5 THEN s.last_error \
                         WHEN s.last_error IS NOT NULL THEN 'the last apply failed: \
                           improv.status tells the model''s owner why' END), \
                    s.incremental_applies, s.rebuilds, s.fold_bytes, s.engine_bytes \
             FROM improv.model m \
             LEFT JOIN improv.sync_state s ON s.model_id = m.id AND $4 \
             LEFT JOIN pg_replication_slots r ON r.slot_name = s.slot \
               AND r.database = current_database() \
             WHERE m.id = $1"
            ),
            None,
            &[
                mid.into(),
                served_database().into(),
                running.into(),
                open.into(),
                theirs.into(),
            ],
        )?;
        let r = t.first();
        Ok((
            r.get::<String>(1)?.unwrap_or_default(),
            r.get::<String>(2)?,
            r.get::<i64>(3)?,
            r.get::<String>(4)?,
            r.get::<pgrx::datum::TimestampWithTimeZone>(5)?,
            r.get::<i64>(6)?,
            r.get::<String>(7)?,
            r.get::<i64>(8)?,
            r.get::<i64>(9)?,
            r.get::<i64>(10)?,
            r.get::<i64>(11)?,
        ))
    };
    super::owner::as_catalog(|| Spi::connect(read))
}

unsafe extern "C-unwind" {
    /// Postgres's SIGTERM handler (`tcop/postgres.c`). pgrx binds it as a
    /// guarded Rust fn, which is no signal handler: the C symbol. Its
    /// signature follows `SIGNAL_ARGS`, which PG 19 widened from `(int)` to
    /// `(int, const pg_signal_info *)`.
    #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18"))]
    fn die(signal: std::ffi::c_int);
    #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17", feature = "pg18")))]
    fn die(signal: std::ffi::c_int, siginfo: *const pg_sys::pg_signal_info);
}

/// The sync worker's entry point.
#[pg_guard]
#[unsafe(no_mangle)]
pub extern "C-unwind" fn improv_worker_main(_arg: pg_sys::Datum) {
    BackgroundWorker::attach_signal_handlers(SignalWakeFlags::SIGHUP);
    // SIGTERM is Postgres's `die` (as in worker_spi): an interrupt, so the
    // CHECK_FOR_INTERRUPTS in a long SPI call or in [`wait_latch`] ends the
    // worker with a FATAL. pgrx's handler only set a flag the main loop read
    // between polls, so a fast shutdown hung while a decode waited for WAL
    // past the flush position (which, the walwriter gone, never came) or a
    // poll ran on (D14).
    // SAFETY: installs Postgres's own handler, before any work.
    unsafe {
        #[cfg(any(feature = "pg15", feature = "pg16", feature = "pg17"))]
        pg_sys::pqsignal(pg_sys::SIGTERM as i32, Some(die));
        #[cfg(not(any(feature = "pg15", feature = "pg16", feature = "pg17")))]
        pg_sys::pqsignal_be(pg_sys::SIGTERM as i32, Some(die));
    }
    // pg_upgrade starts both clusters in binary-upgrade mode with their
    // configured preload, and checks (then copies) the slot: hold nothing.
    // Status 0, so the postmaster does not restart the worker.
    // SAFETY: a plain read of a postmaster global, and a normal exit.
    unsafe {
        if pg_sys::IsBinaryUpgrade {
            pg_sys::proc_exit(0);
        }
    }
    let db = DATABASE
        .get()
        .and_then(|c| c.into_string().ok())
        .unwrap_or_else(|| "postgres".into());
    BackgroundWorker::connect_worker_to_spi(Some(&db), None);
    // SAFETY: registers a plain callback, once, before any work.
    unsafe { pg_sys::on_proc_exit(Some(abandon_rounds), pg_sys::Datum::from(0)) };
    // The live engine's FIXPOINT step splits large layouts over threads:
    // in a Postgres backend, at most the parallel workers one query may use,
    // as trigger and commit mode cap `evaluate`.
    // SAFETY: reading a GUC variable on the backend thread.
    let gather = unsafe { pg_sys::max_parallel_workers_per_gather };
    improv_engine::dataflow::set_max_workers(usize::try_from(gather).unwrap_or(0) + 1);
    // The slot sends values as text in this session's style: the one every
    // load reads them in. `live` reads dates as ISO and a zoneless
    // `timestamp` as UTC, as the docs promise.
    // No JIT: once autovacuum has analyzed a catalog of ~1,000 models, the
    // per-poll queries pass jit_above_cost and were compiled on every
    // poll, 2.5x the idle worker's CPU (0.11 to 0.27 of a core).
    BackgroundWorker::transaction(|| {
        for (name, value) in super::owner::STYLE {
            let (name, value) = (name.to_string_lossy(), value.to_string_lossy());
            Spi::run(&format!("SET {name} = '{value}'")).expect("set the session style");
        }
        Spi::run("SET jit = off").expect("turn JIT off");
        // One connection writes every model's results in turn: a lock that a
        // session holds on one model (an open transaction that ran recalc)
        // must fail that model, to be retried, and not stop all the others.
        Spi::run("SET lock_timeout = '1s'").expect("set the lock timeout")
    });
    log!("pg_improv sync worker started on database {db:?}");
    let mut swept = Instant::now();
    loop {
        let poll = Duration::from_millis(POLL_MS.get().max(10) as u64);
        // While engine rounds run, wake often to write each one's results
        // as it ends; the slot is still polled every `poll`.
        let mut wait = poll.saturating_sub(swept.elapsed());
        if busy() {
            wait = wait.min(REPLY_WAIT);
        }
        if !BackgroundWorker::wait_latch(Some(wait)) {
            break; // the postmaster died (SIGTERM ends the worker in the wait)
        }
        if BackgroundWorker::sighup_received() {
            // pgrx's latch wait does not reload the configuration (its
            // SIGHUP handler only flags it): reload here, as a backend's
            // main loop does, so `poll_ms` and `max_changes` follow
            // `pg_reload_conf()`.
            // SAFETY: outside any transaction, as `PostgresMain` calls it.
            unsafe {
                (&raw mut pg_sys::ConfigReloadPending).write_volatile(0);
                pg_sys::ProcessConfigFile(pg_sys::GucContext::PGC_SIGHUP);
            }
            log!(
                "pg_improv sync: reloaded the configuration (poll_ms = {}, max_changes = {})",
                POLL_MS.get(),
                MAX_CHANGES.get()
            );
        }
        if busy() {
            finish_ready();
        }
        // Within a millisecond of due: the latch wait counts whole ms.
        if swept.elapsed() + Duration::from_millis(1) < poll {
            continue;
        }
        // Nothing to do until the extension (0.11.0 or later: the shared
        // slot) is installed in this database. (A Postgres ERROR is not a
        // Rust `Err`: querying a missing `improv.*` table would unwind out
        // of the worker and kill it.)
        if !BackgroundWorker::transaction(installed) {
            // A re-created extension reuses model ids: forget them.
            LIVE.with(|l| l.borrow_mut().clear());
            INFLIGHT.with(|f| f.borrow_mut().clear());
            PEEKED_TO.set(0);
            release_slot();
            orphaned();
            swept = Instant::now();
            continue;
        }
        sweep();
        swept = Instant::now();
    }
    log!("pg_improv sync worker stopping");
    // A bgworker that exits with status 0 is never restarted; exit 1, as the
    // FATAL of a SIGTERM (`pg_terminate_backend`) does, so the worker comes
    // back after `bgw_restart_time`; the slot position makes that restart
    // lossless. During a server shutdown the postmaster starts no workers.
    // SAFETY: `proc_exit` runs the backend's exit callbacks and never returns.
    unsafe { pg_sys::proc_exit(1) };
}

/// `f` in its own worker transaction, a Postgres ERROR as an `Err`. The
/// transaction commits when `f` succeeds and aborts when it fails, so a
/// failed apply leaves none of its result writes behind (a write that
/// failed for want of disk would otherwise commit the rows before it). The
/// abort also releases what the error left held: LWLocks
/// (`ReplicationSlotAllocationLock`, when every slot is in use), buffer
/// pins, the owner switch.
fn in_txn<R>(f: impl FnOnce() -> Res<R>) -> Result<R, String> {
    let f = AssertUnwindSafe(f);
    // SAFETY: the worker's main loop calls this outside any transaction,
    // as `BackgroundWorker::transaction` starts one.
    unsafe {
        pg_sys::SetCurrentStatementStartTimestamp();
        pg_sys::StartTransactionCommand();
        pg_sys::PushActiveSnapshot(pg_sys::GetTransactionSnapshot());
    }
    let r = PgTryBuilder::new(move || {
        // The whole wrapper, not its field: closures capture disjointly.
        let f = f;
        update_gate().map_err(|e| e.to_string())?;
        (f.0)().map_err(|e| e.to_string())
    })
    .catch_others(|e| {
        Err(match e {
            CaughtError::PostgresError(r)
            | CaughtError::ErrorReport(r)
            | CaughtError::RustPanic { ereport: r, .. } => r.message().to_string(),
        })
    })
    .execute();
    // SAFETY: ends the transaction started above; the error state (if any)
    // was flushed by `execute`.
    unsafe {
        if r.is_ok() {
            pg_sys::PopActiveSnapshot();
            pg_sys::CommitTransactionCommand();
        } else {
            pg_sys::AbortCurrentTransaction();
        }
    }
    r
}

/// WAL the slot may lag with nothing to apply before an idle advance.
const IDLE_ADVANCE: u64 = 16 << 20;
/// How often the worker checks for finished engine rounds while one runs.
const REPLY_WAIT: Duration = Duration::from_millis(5);
/// A failing model's first retry delay, doubled per failure up to the max.
const RETRY_FIRST: Duration = Duration::from_millis(500);
const RETRY_MAX: Duration = Duration::from_secs(60);

/// One poll: decode the shared slot once, route each transaction's changes
/// to the models bound to its relations, start each model's share on its
/// engine ([`tick`]), write the results of every round that has ended
/// ([`finish_ready`]), then confirm the slot. A model whose round still
/// runs waits in [`INFLIGHT`]: the next polls skip it (one batch in flight
/// per model keeps its order), and the slot stops before its batch
/// ([`live::slot_hold`]), so it moves only past what every model applied. A
/// model that fails has dropped its live state and rebuilds from its tables
/// on its next poll, which does not need the WAL it skipped (so it never
/// holds the others back). Each model records its own progress with its
/// result writes, and skips transactions that ended at or before it: a
/// crash between the models' commits and the slot's advance re-reads the
/// batch, and re-applies none of it.
fn sweep() {
    release_slot();
    let listed = match listing() {
        Ok(Some(m)) => m,
        Ok(None) => return,
        Err(e) => return log!("pg_improv sync: listing models: {e}"),
    };
    let listed: &[Listed] = &listed;
    LIVE.with(|l| {
        l.borrow_mut()
            .retain(|mid, _| listed.iter().any(|m| m.id == *mid))
    });
    RETRY.with(|r| {
        r.borrow_mut()
            .retain(|mid, _| listed.iter().any(|m| m.id == *mid))
    });
    PARTITIONS.with(|p| {
        p.borrow_mut()
            .retain(|mid, _| listed.iter().any(|m| m.id == *mid))
    });
    // shortcut: dropping a model whose round runs waits for the round
    // (`Engine`'s drop joins its thread); detach it if that ever matters.
    INFLIGHT.with(|f| {
        f.borrow_mut()
            .retain(|mid, _| listed.iter().any(|m| m.id == *mid))
    });
    if listed.is_empty() {
        // No model to serve: drop the slot rather than let it retain WAL;
        // the next model to enter logical mode gets a new one.
        if let Err(e) = in_txn(|| drop_slot(SLOT)) {
            log!("pg_improv sync: dropping {SLOT}: {e}");
        }
        drop_queued();
        return;
    }
    // Slot creation needs a transaction that has not written (and a failed
    // attempt leaves a half-made slot with no plugin): its own transaction.
    // Making one waits for every transaction that is open to end. The first
    // attempt gives up at the session's lock_timeout, so that every model's
    // last_error says so; the ones after it wait as long as it takes, since
    // each attempt starts over, and open transactions may always overlap.
    match in_txn(|| ensure_slot(SLOT_WAITS.get())) {
        Err(e) => return slot_error(listed, &format!("creating the slot {SLOT}: {e}")),
        // The publication was dropped by hand: make it; the slot follows.
        Ok(None) => {
            if let Err(e) = in_txn(sync_publication) {
                slot_error(listed, &format!("creating the publication {SLOT}: {e}"));
            }
            return;
        }
        Ok(Some(Slot::Kept)) => {}
        // A new slot starts at the current WAL position, so the models'
        // recorded progress (a restored dump's, an upgrade's, or a slot
        // dropped by hand or invalidated) no longer applies: each catches up
        // from scratch. An invalidation stays each model's `last_error`
        // until its rebuild succeeds.
        Ok(Some(made)) => {
            log!("pg_improv sync: created the slot {SLOT}");
            // Rounds read from the old slot: every model rebuilds instead.
            INFLIGHT.with(|f| f.borrow_mut().clear());
            let note = match made {
                Slot::Recreated(why) => {
                    let note = format!(
                        "the slot {SLOT} was invalidated ({why}), so the WAL it held is gone: \
                         made a new one, and every model rebuilds from its tables"
                    );
                    log!("pg_improv sync: {note}");
                    Some(note)
                }
                _ => None,
            };
            let reset = in_txn(|| {
                Spi::run_with_args(
                    "UPDATE improv.sync_state \
                     SET confirmed_lsn = NULL, last_applied_at = NULL, last_error = $1",
                    &[note.clone().into()],
                )?;
                Ok(())
            });
            if let Err(e) = reset {
                return log!("pg_improv sync: resetting progress: {e}");
            }
        }
    }
    let peeked = match in_txn(peek) {
        Ok(Some(p)) => p,
        // No WAL since the last decode: nothing to route, nor to confirm.
        Ok(None) => Peeked {
            stream: pgoutput::Stream::default(),
            full: true,
            flush: 0,
        },
        Err(e) => {
            slot_error(listed, &format!("reading the slot {SLOT}: {e}"));
            unreadable();
            return;
        }
    };
    UNREAD.set(0);
    slot_ok();
    let mut by_rel: HashMap<u32, Vec<i64>> = HashMap::new();
    for m in listed {
        for r in &m.rels {
            by_rel.entry(*r).or_default().push(m.id);
        }
    }
    let mut routed = live::route(&peeked.stream.done, &by_rel);
    let rels = &peeked.stream.relations;
    // Where the in-flight models skipped below start: what this decode
    // routes them is unapplied even once their round ends this sweep.
    let mut held = Vec::new();
    for m in listed {
        let mut txns = routed.remove(&m.id).unwrap_or_default();
        // The slot holds while a round runs, so later polls decode its
        // batch again: what a model recorded, it skips.
        if let Some(c) = m.confirmed {
            txns.retain(|t| t.end_lsn > c);
        }
        // One batch in flight per model keeps its order: the rest waits
        // (the slot holds before it) until that batch's results are written.
        if let Some(first) = INFLIGHT.with(|f| f.borrow().get(&m.id).map(|f| f.first)) {
            held.push(first);
            continue;
        }
        let moved = PARTITIONS.with(|p| {
            p.borrow_mut()
                .insert(m.id, m.partitions.clone())
                .is_some_and(|was| was != m.partitions)
        });
        if moved {
            log!(
                "pg_improv sync: model {}: rebuilding (partitions changed)",
                m.name
            );
            LIVE.with(|l| l.borrow_mut().remove(&m.id));
            // An attached partition needs the root's replica identity.
            if let Err(e) = in_txn(|| ensure_replica_identity(m.id)) {
                log!("pg_improv sync: model {}: {e}", m.name);
            }
        }
        let current = LIVE.with(|l| {
            l.borrow()
                .get(&m.id)
                .is_some_and(|l| l.version == m.version && l.name == m.name)
        });
        if txns.is_empty() && m.caught_up && current {
            continue; // nothing for it, and its live state is current
        }
        // A failing model is retried with backoff: each retry is a full
        // rebuild, which must not stall the other models every poll.
        let now = Instant::now();
        if RETRY.with(|r| r.borrow().get(&m.id).is_some_and(|(at, _)| now < *at)) {
            continue;
        }
        match in_txn(|| tick(m.id, &m.name, txns, rels)) {
            Ok(Some(f)) => INFLIGHT.with(|i| {
                i.borrow_mut().insert(m.id, f);
            }),
            r => settle(m.id, &m.name, r.map(|_| ()), now),
        }
    }
    // The rounds that ended while the others were started.
    finish_ready();
    // A poll that stopped short of `max_changes` decoded the WAL up to at
    // least the flush position read before it, so the slot may move there
    // even past WAL with nothing for any model (which otherwise it would
    // retain forever while the bound tables are idle).
    let last = peeked.stream.done.last().map(|t| t.end_lsn);
    let target = if peeked.full {
        last
    } else {
        Some(last.unwrap_or(0).max(peeked.flush))
    };
    let Some(target) = target else {
        return drop_queued();
    };
    // A model whose round still runs has not recorded its batch: the slot
    // stops before it, so a crash decodes it again.
    INFLIGHT.with(|f| held.extend(f.borrow().values().map(|f| f.first)));
    let target = live::slot_hold(target, &peeked.stream.done, held);
    // After a standby snapshot, advance once more even when idle, so the
    // restart point passes it and idle peeks stop re-decoding the batch.
    let eager = last.is_some() || SNAPSHOT_PENDING.get();
    match in_txn(|| advance(target, eager)) {
        Err(e) => log!("pg_improv sync: advancing {SLOT}: {e}"),
        Ok(true) if last.is_none() => SNAPSHOT_PENDING.set(false),
        Ok(true) => {
            SNAPSHOT_PENDING.set(true);
            // The slot's restart point only moves past a running-xacts WAL
            // record (the bgwriter logs one every 15 s), and every peek and
            // advance re-decodes from it. Log one now, once per poll that
            // applied something, in a transaction without an xid (one
            // logged inside a model's transaction names it as running and
            // pins the restart point), so the next advance moves it here
            // and a poll re-reads about one batch of WAL. The C call that
            // `pg_log_standby_snapshot()` makes: PG 15 has no such SQL
            // function, and there each poll re-decoded up to 15 s of WAL.
            let _ = in_txn(|| {
                // SAFETY: on the worker's thread, as the SQL function runs
                // it; a logical slot implies `wal_level` >= replica.
                unsafe {
                    if !pg_sys::RecoveryInProgress() {
                        pg_sys::LogStandbySnapshot();
                    }
                }
                Ok(())
            });
        }
        Ok(_) => {}
    }
    drop_queued();
}

/// With pg_improv not installed (a `DROP EXTENSION`, which cannot drop a
/// slot), drop the database's `improv_db` slot, which would retain WAL
/// forever, and its publication. Logs once per drop; idle otherwise.
fn orphaned() {
    let r = in_txn(|| {
        let slot = Spi::connect(|c| -> Res<_> {
            let t = c.select(
                "SELECT EXISTS (SELECT 1 FROM pg_replication_slots \
                   WHERE slot_name = $1 AND database = current_database()), \
                        EXISTS (SELECT 1 FROM pg_publication WHERE pubname = $1)",
                None,
                &[SLOT.into()],
            )?;
            let r = t.first();
            Ok((
                r.get::<bool>(1)? == Some(true),
                r.get::<bool>(2)? == Some(true),
            ))
        })?;
        if slot.0 {
            // Read-only SPI: a slot drop refuses a transaction that wrote.
            Spi::connect(|c| -> Res<()> {
                c.select("SELECT pg_drop_replication_slot($1)", None, &[SLOT.into()])?;
                Ok(())
            })?;
        }
        Ok(slot)
    });
    match r {
        Ok((false, false)) => {}
        Ok((slot, publication)) => {
            if publication {
                if let Err(e) = in_txn(|| {
                    Spi::run(&format!("DROP PUBLICATION {}", pm::quote_ident(SLOT)))?;
                    Ok(())
                }) {
                    return log!("pg_improv sync: dropping the publication {SLOT}: {e}");
                }
            }
            log!(
                "pg_improv sync: pg_improv is not installed in this database: dropped the \
                 {} {SLOT}, which nothing reads",
                match (slot, publication) {
                    (true, true) => "slot and publication",
                    (true, false) => "slot",
                    _ => "publication",
                }
            );
        }
        Err(e) => log!("pg_improv sync: dropping the slot {SLOT}: {e}"),
    }
}

/// A Postgres ERROR in a slot function (the peek of an invalidated slot)
/// leaves the slot acquired by this session, and an acquired slot cannot be
/// dropped: a background worker has no `PostgresMain` error cleanup to
/// release it, so each poll does that first.
fn release_slot() {
    // SAFETY: a read of this backend's own global, and the release of the
    // slot it holds, as `PostgresMain`'s error cleanup does.
    unsafe {
        if !pg_sys::MyReplicationSlot.is_null() {
            pg_sys::ReplicationSlotRelease();
        }
    }
}

/// The shared slot (or its publication) failed, so no model follows its
/// tables: record why as every model's `last_error`, which `improv.status`
/// shows, and log it once rather than every poll.
fn slot_error(listed: &[Listed], e: &str) {
    if SLOT_ERROR
        .with(|s| s.replace(Some(e.to_string())))
        .as_deref()
        != Some(e)
    {
        log!("pg_improv sync: {e}");
    }
    let ids: Vec<i64> = listed.iter().map(|m| m.id).collect();
    let _ = in_txn(|| {
        Spi::run_with_args(
            "UPDATE improv.sync_state SET last_error = $2 \
             WHERE model_id = ANY($1) AND last_error IS DISTINCT FROM $2",
            &[ids.into(), e.into()],
        )?;
        Ok(())
    });
}

/// Reads of the slot that may fail in a row before it is made again.
const UNREADABLE: u32 = 10;

/// The slot could not be read.  Most such errors pass, but a change that
/// cannot be decoded stays the next one in the slot for good: pgoutput looks
/// the publication up as of each change, so one written while it was dropped
/// (and this worker away, or [`ensure_slot`] would know) fails every read on
/// PG 15 to 17, although the publication is back.  After [`UNREADABLE`]
/// failures in a row, drop the slot: the next poll makes a new one, and each
/// model rebuilds from its tables, which hold what the slot could not give.
fn unreadable() {
    UNREAD.set(UNREAD.get() + 1);
    if UNREAD.get() < UNREADABLE {
        return;
    }
    UNREAD.set(0);
    release_slot();
    match in_txn(|| drop_slot(SLOT)) {
        Ok(()) => log!(
            "pg_improv sync: dropped the slot {SLOT}, which could not be read {UNREADABLE} times \
             in a row: every model rebuilds from its tables"
        ),
        Err(e) => log!("pg_improv sync: dropping the slot {SLOT}, which cannot be read: {e}"),
    }
}

/// The slot was read after a [`slot_error`]: clear that error.
fn slot_ok() {
    if let Some(e) = SLOT_ERROR.with(|s| s.take()) {
        log!("pg_improv sync: reading the slot {SLOT} again");
        let _ = in_txn(|| {
            Spi::run_with_args(
                "UPDATE improv.sync_state SET last_error = NULL WHERE last_error = $1",
                &[e.into()],
            )?;
            Ok(())
        });
    }
}

fn drop_queued() {
    if let Err(e) = in_txn(drop_queued_slots) {
        log!("pg_improv sync: dropping queued slots: {e}");
    }
}

/// The key of the advisory lock an `ALTER EXTENSION pg_improv UPDATE`
/// holds exclusively for its whole transaction (each update script takes it
/// first, as `pg_catalog.hashtext('improv.update')`) and each worker
/// transaction holds shared before it reads a catalog table.
const UPDATE_LOCK: &std::ffi::CStr = c"improv.update";

/// The session that loads the catalog from a dump, if one does: it holds this
/// advisory lock from before its first row commits until it ends
/// (`improv.restore_rows`).  Any role can take an advisory lock, so one counts
/// only when its holder is, or may become (`pg_restore --role`), a role that
/// loads the catalog past its keys.
const RESTORING: &str = "SELECT l.pid FROM pg_locks l \
     JOIN pg_database d ON d.oid = l.database AND d.datname = current_database() \
     JOIN pg_stat_activity a ON a.pid = l.pid \
     WHERE l.locktype = 'advisory' AND l.objid = hashtext('improv.restore')::oid \
       AND l.objsubid = 1 AND l.mode = 'ShareLock' AND l.granted \
       AND EXISTS (SELECT 1 FROM pg_roles r WHERE pg_has_role(a.usesysid, r.oid, 'MEMBER') \
         AND has_parameter_privilege(r.oid, 'session_replication_role', 'SET')) LIMIT 1";

/// Whether [`RESTORING`] finds a session.
pub(crate) fn restoring() -> Res<bool> {
    Spi::connect(|c| {
        let t = c.select(&format!("SELECT EXISTS ({RESTORING})"), None, &[])?;
        Ok(t.first().get::<bool>(1)? == Some(true))
    })
}

/// Wait out a running `ALTER EXTENSION pg_improv UPDATE` before this
/// transaction touches the catalog. The update locks catalog tables one
/// after another (an `ALTER POLICY` is an ACCESS EXCLUSIVE lock), and a
/// poll reads them in another order: with the poll holding a read lock the
/// update wanted and waiting on one it held, Postgres broke the deadlock by
/// failing the update (seen in CI on PG 17). Read-only: the lock takes no
/// transaction id, so an idle poll still writes no WAL.
fn update_gate() -> Res<()> {
    let key = UPDATE_LOCK.to_str().unwrap_or("improv.update");
    Spi::connect(|c| {
        c.select(
            "SELECT pg_catalog.pg_advisory_xact_lock_shared(pg_catalog.hashtext($1))",
            None,
            &[key.into()],
        )
        .map(drop)
    })?;
    Ok(())
}

/// Whether pg_improv's L2 catalog, 0.11.0's shared slot included, exists in
/// the worker's database.
fn installed() -> bool {
    // Read-only SPI: pgrx's `get_one` assigns a transaction id, so every
    // idle poll would write a commit record (see [`advance`]).
    Spi::connect(|c| {
        c.select(
            "SELECT to_regclass('improv.sync_state') IS NOT NULL \
               AND to_regclass('improv.slot_to_drop') IS NOT NULL \
               AND to_regprocedure('improv.sync_publication()') IS NOT NULL",
            None,
            &[],
        )?
        .first()
        .get::<bool>(1)
    })
    .ok()
    .flatten()
        == Some(true)
}

/// The models to serve this poll: the last listing while nothing can have
/// changed it, else a new one ([`list_models`]). Re-listing every poll was
/// the idle worker's main cost at 1,000 models.
///
/// Every change to what [`list_models`] reads is made by a transaction
/// with an xid. A listing whose snapshot had no transaction running and
/// every xid below `next` (read before it) completed saw all of them, so
/// it holds while `next` is still the next xid. A transaction left open
/// across the listing fails that test: nothing is kept.
///
/// `None` while a session restores a dump here.
fn listing() -> Result<Option<Rc<[Listed]>>, String> {
    // SAFETY: reads shared memory under its lock, on the worker's thread.
    let next = unsafe { pg_sys::ReadNextFullTransactionId() }.value;
    if let Some(kept) = LISTED
        .with(|l| l.borrow().clone())
        .filter(|(at, _)| *at == next)
    {
        return Ok(Some(kept.1));
    }
    let (listed, settled, free) = in_txn(|| {
        let (listed, settled) = list_models()?;
        // While a dump loads, the publication, bound tables and results are
        // still to come, and the restore fails on what the worker made or
        // wrote first.  Asked after the listing: the session that loaded a
        // listed model's sync state still has the lock, or has ended.
        // The try alone answers almost every poll, without reading pg_locks.
        let free = Spi::connect(|c| -> Res<bool> {
            let t = c.select(
                "SELECT pg_try_advisory_xact_lock(hashtext('improv.restore'))",
                None,
                &[],
            )?;
            Ok(t.first().get::<bool>(1)? == Some(true))
        })? || !restoring()?;
        Ok((listed, settled, free))
    })?;
    if WAITS.replace(!free) == free {
        log!(
            "pg_improv sync: {}",
            if free {
                "the restore has ended"
            } else {
                "waiting for a session that restores a dump (improv.status names it) to end"
            }
        );
    }
    if !free {
        return Ok(None);
    }
    debug1!("pg_improv sync: listed {} models", listed.len());
    let listed: Rc<[Listed]> = listed.into();
    let keep = settled == Some(next);
    LISTED.with(|l| *l.borrow_mut() = keep.then(|| (next, listed.clone())));
    Ok(Some(listed))
}

/// A logical-mode model with sync state, as one poll sees it.
struct Listed {
    id: i64,
    name: String,
    /// Its `model_version`.
    version: i64,
    /// Whether it has caught up once since its progress was reset.
    caught_up: bool,
    /// Its recorded progress (`confirmed_lsn`).
    confirmed: Option<u64>,
    /// The relations it binds.
    rels: Vec<u32>,
    /// Their partitions, each with its relfilenode: attaching, detaching or
    /// dropping a partition, or truncating one (published via its root,
    /// a partition's `TRUNCATE` is not sent), moves rows without a row
    /// change in the WAL, so a change here rebuilds.
    partitions: Option<String>,
}

/// The models in logical mode that have sync state, in id order, and the
/// listing snapshot's `xmax` when no transaction was running in it (its
/// `xmin` equals its `xmax`; `None` otherwise), for [`listing`].
fn list_models() -> Res<(Vec<Listed>, Option<u64>)> {
    let settled = Spi::connect(|c| -> Res<Option<u64>> {
        let t = c.select(
            "SELECT pg_snapshot_xmax(s)::text::int8 \
             FROM pg_current_snapshot() s WHERE pg_snapshot_xmin(s) = pg_snapshot_xmax(s)",
            None,
            &[],
        )?;
        Ok(t.first()
            .get::<i64>(1)
            .ok()
            .flatten()
            .and_then(|x| u64::try_from(x).ok()))
    })?;
    let listed = Spi::connect(|c| -> Res<_> {
        c.select(
            "SELECT m.id, m.name, coalesce(v.tx, 0), \
                    s.confirmed_lsn IS NOT NULL OR s.last_applied_at IS NOT NULL, \
                    ARRAY(SELECT DISTINCT b.rel::oid::int8 FROM improv.binding b \
                          WHERE b.model_id = m.id), \
                    (SELECT string_agg(c.oid || ':' || c.relfilenode, ',' ORDER BY c.oid) \
                     FROM pg_class c WHERE c.oid IN ( \
                       WITH RECURSIVE p(rel) AS ( \
                           SELECT i.inhrelid FROM improv.binding b \
                           JOIN pg_inherits i ON i.inhparent = b.rel WHERE b.model_id = m.id \
                         UNION \
                           SELECT i.inhrelid FROM pg_inherits i JOIN p ON i.inhparent = p.rel) \
                       SELECT rel FROM p)), \
                    s.confirmed_lsn::text \
             FROM improv.model m JOIN improv.sync_state s ON s.model_id = m.id \
             LEFT JOIN improv.model_version v ON v.model_id = m.id \
             WHERE m.sync_mode = 'logical' ORDER BY m.id",
            None,
            &[],
        )?
        .map(|r| {
            Ok(Listed {
                id: req(&r, 1)?,
                name: req(&r, 2)?,
                version: req(&r, 3)?,
                caught_up: req(&r, 4)?,
                rels: req::<Vec<i64>>(&r, 5)?
                    .into_iter()
                    .map(u32::try_from)
                    .collect::<Result<_, _>>()?,
                partitions: r.get(6)?,
                confirmed: r.get::<String>(7)?.as_deref().and_then(pgoutput::parse_lsn),
            })
        })
        .collect()
    });
    Ok((listed?, settled))
}

/// What [`ensure_slot`] did.
enum Slot {
    /// The slot was there, usable.
    Kept,
    /// Made it: there was none, or one without the plugin.
    Created,
    /// Dropped one that was invalidated (why) and made it again.
    Recreated(String),
}

/// Make sure the shared slot exists with the `pgoutput` plugin. Runs in its
/// own worker transaction, before anything in it writes (Postgres refuses
/// to create a slot otherwise). A slot left without a plugin by an earlier
/// failed creation, or invalidated (its WAL removed past
/// `max_slot_wal_keep_size`, or a recovery conflict), is dropped and made
/// again; a peek of an invalidated slot fails every time. Returns what it
/// did (after a new slot the models catch up with a full recompute), or
/// `None` while the publication does not exist: a slot must not start
/// before it, or decoding the WAL in between fails on the missing
/// publication. `patient`: make it without a lock timeout.
///
/// `improv.max_slot_lag` is compared with the position the worker has
/// confirmed: how far it is behind.  The slot's restart point also stays
/// behind for an open transaction, whichever database it writes in, and a new
/// slot could not be made until that same transaction ended.
///
/// A publication that is not the one of the last poll was dropped and made
/// again.  What was written to the bound tables in between cannot be decoded:
/// PG 15 to 17 fail on it ([`unreadable`]), PG 18 and later skip it with a
/// warning.  So the slot is made again too, and every model rebuilds.
fn ensure_slot(patient: bool) -> Res<Option<Slot>> {
    // Read-only SPI only (`Spi::connect` + `select`): pgrx's `get_one*` and
    // `run*` helpers go through `connect_mut`, which assigns a transaction
    // id, and Postgres refuses to create a slot in a transaction that has
    // one ("…that has performed writes").
    let (published, plugin, invalid) = Spi::connect(|c| -> Res<_> {
        // `invalidation_reason` is PG 17+, `conflicting` PG 16+; `lost`
        // (PG 13+) is a slot whose WAL was removed.
        let t = c.select(
            "SELECT (SELECT oid FROM pg_publication WHERE pubname = $1), \
                    (SELECT plugin::text FROM pg_replication_slots WHERE slot_name = $1), \
                    (SELECT coalesce(to_jsonb(r) ->> 'invalidation_reason', \
                              CASE WHEN r.wal_status = 'lost' THEN 'wal_removed' \
                                   WHEN to_jsonb(r) ->> 'conflicting' = 'true' \
                                   THEN 'rows_removed' \
                                   WHEN $2 > 0 AND pg_current_wal_lsn() - r.confirmed_flush_lsn \
                                          > $2::numeric * 1048576 \
                                   THEN 'improv.max_slot_lag exceeded, ' \
                                     || pg_size_pretty(pg_current_wal_lsn() \
                                                       - r.confirmed_flush_lsn) \
                                     || ' behind' END) \
                     FROM pg_replication_slots r WHERE r.slot_name = $1)",
            None,
            &[SLOT.into(), MAX_SLOT_LAG.get().into()],
        )?;
        let r = t.first();
        Ok((
            r.get::<pg_sys::Oid>(1)?,
            r.get::<String>(2)?,
            r.get::<String>(3)?,
        ))
    })?;
    if published.is_none() {
        return Ok(None);
    }
    let replaced = PUBLICATION.get().is_some_and(|was| Some(was) != published);
    let invalid = invalid
        .or_else(|| replaced.then(|| format!("the publication {SLOT} was dropped and made again")));
    let made = match (plugin.as_deref(), invalid) {
        (Some("pgoutput"), None) => {
            PUBLICATION.set(published);
            return Ok(Some(Slot::Kept));
        }
        (None, _) => Slot::Created,
        (Some(_), why) => {
            Spi::connect(|c| -> Res<()> {
                c.select("SELECT pg_drop_replication_slot($1)", None, &[SLOT.into()])?;
                Ok(())
            })?;
            why.map_or(Slot::Created, Slot::Recreated)
        }
    };
    // PG 17+: a failover slot, which a standby with `sync_replication_slots`
    // keeps in step, so after a promotion the worker continues on it with
    // its models' progress (otherwise it makes a new slot and each model
    // rebuilds).
    let create = if cfg!(any(feature = "pg15", feature = "pg16")) {
        "SELECT pg_create_logical_replication_slot($1, 'pgoutput')"
    } else {
        "SELECT pg_create_logical_replication_slot($1, 'pgoutput', failover => true)"
    };
    PgTryBuilder::new(|| {
        Spi::connect(|c| -> Res<()> {
            if patient {
                c.select("SELECT set_config('lock_timeout', '0', true)", None, &[])?;
            }
            c.select(create, None, &[SLOT.into()])?;
            Ok(())
        })
    })
    .catch_when(PgSqlErrorCode::ERRCODE_LOCK_NOT_AVAILABLE, |_| {
        SLOT_WAITS.set(true);
        Err("it waits for the transactions that are open to end".into())
    })
    .execute()?;
    SLOT_WAITS.set(false);
    PUBLICATION.set(published);
    Ok(Some(made))
}

/// One decode of the shared slot.
struct Peeked {
    stream: pgoutput::Stream,
    /// The decode returned `max_changes` rows, so it may have stopped early.
    full: bool,
    /// The WAL flush position read just before the decode.
    flush: u64,
}

/// The decode under `log_min_messages = fatal`: every decoding context
/// logs "starting logical decoding" and "found consistent point" at LOG,
/// which outranks ERROR in the server log (so `warning` would not hide
/// them), and an idle worker at `poll_ms = 200` made about 310 MB of log a
/// day. The worker catches and logs its errors itself.
const QUIET: &str = "SELECT set_config('log_min_messages', 'fatal', true)";

/// One decode of the shared slot, or `None` when no WAL was written since
/// the last complete one (so an idle worker does not decode at all).
fn peek() -> Res<Option<Peeked>> {
    let max = MAX_CHANGES.get().max(1);
    let got = Spi::connect(|c| -> Res<_> {
        let t = c.select(
            "SELECT pg_current_wal_insert_lsn()::text, pg_current_wal_flush_lsn()::text",
            None,
            &[],
        )?;
        let r = t.first();
        let lsn = |i| -> Res<u64> {
            Ok(r.get::<String>(i)?
                .as_deref()
                .and_then(pgoutput::parse_lsn)
                .ok_or("cannot read the WAL position")?)
        };
        let (insert, flush) = (lsn(1)?, lsn(2)?);
        if insert <= PEEKED_TO.get() {
            return Ok(None);
        }
        c.select(QUIET, None, &[])?;
        let rows: Vec<Vec<u8>> = c
            .select(
                "SELECT data FROM pg_logical_slot_peek_binary_changes( \
                   $1, NULL, $2, 'proto_version', '1', 'publication_names', $1)",
                None,
                &[SLOT.into(), max.into()],
            )?
            .map(|r| req(&r, 1))
            .collect::<Res<_>>()?;
        Ok(Some((flush, rows)))
    })?;
    let Some((flush, rows)) = got else {
        return Ok(None);
    };
    let mut stream = pgoutput::Stream::default();
    for data in &rows {
        stream.feed(data)?;
    }
    let full = rows.len() >= max as usize;
    // A decode that stopped short read everything flushed before it; WAL
    // inserted but not yet flushed is past `flush`, so it is read next poll.
    PEEKED_TO.set(if full { 0 } else { flush });
    Ok(Some(Peeked {
        stream,
        full,
        flush,
    }))
}

/// Confirm the slot up to `target` when it is past the slot's position: at
/// once when `eager`, else only once the slot lags by [`IDLE_ADVANCE`].
/// Returns whether it moved.
///
/// Read-only SPI throughout: a transaction id would write a commit record
/// past the slot's new position, so the slot would never catch up to the
/// end of the WAL. An idle worker would then write WAL (and decode it)
/// every poll, and `pg_upgrade` refuses a slot that has not caught up.
fn advance(target: u64, eager: bool) -> Res<bool> {
    Spi::connect(|c| -> Res<bool> {
        let at = c
            .select(
                "SELECT confirmed_flush_lsn::text FROM pg_replication_slots WHERE slot_name = $1",
                None,
                &[SLOT.into()],
            )?
            .first()
            .get::<String>(1)?
            .as_deref()
            .and_then(pgoutput::parse_lsn)
            .ok_or("the slot is gone")?;
        if target <= at || (!eager && target - at < IDLE_ADVANCE) {
            return Ok(false);
        }
        // The advance decodes too, so it would log the same two lines.
        c.select(QUIET, None, &[])?;
        c.select(
            "SELECT pg_replication_slot_advance($1, $2::pg_lsn)",
            None,
            &[SLOT.into(), pgoutput::format_lsn(target).into()],
        )?;
        Ok(true)
    })
}

thread_local! {
    /// The worker's live state per model id (the worker is one thread).
    static LIVE: RefCell<HashMap<i64, Live>> = RefCell::new(HashMap::new());
    /// Failing models: when to retry, and the current delay.
    static RETRY: RefCell<HashMap<i64, (Instant, Duration)>> = RefCell::new(HashMap::new());
    /// Models whose engine round runs, in id order ([`InFlight`]).
    static INFLIGHT: RefCell<BTreeMap<i64, InFlight>> = const { RefCell::new(BTreeMap::new()) };
    /// Each model's partitions as the last poll saw them ([`Listed`]).
    static PARTITIONS: RefCell<HashMap<i64, Option<String>>> = RefCell::new(HashMap::new());
    /// The flush position the last complete decode read to ([`peek`]).
    static PEEKED_TO: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// The last attempt to make the slot gave up waiting for open
    /// transactions ([`ensure_slot`]).
    static SLOT_WAITS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The publication the slot is read with ([`ensure_slot`]).
    static PUBLICATION: std::cell::Cell<Option<pg_sys::Oid>> =
        const { std::cell::Cell::new(None) };
    /// Reads of the slot that failed since the last good one ([`unreadable`]).
    static UNREAD: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The shared slot's last failure, logged once ([`slot_error`]).
    static SLOT_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    /// A standby snapshot was logged that the slot has not advanced past.
    static SNAPSHOT_PENDING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The last listing, while the next xid is still the one it holds for
    /// ([`listing`]).
    static LISTED: RefCell<Option<(u64, Rc<[Listed]>)>> = const { RefCell::new(None) };
    /// The last listing found a restore running ([`RESTORING`]): logged once.
    static WAITS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A model kept loaded between polls, with its live engine.
struct Live {
    /// The model's name and `model_version` when this was built: a change
    /// to either rebuilds.
    name: String,
    version: i64,
    /// The model with its current input cells (the mapper keeps it current).
    model: Model,
    mapper: live::Mapper,
    engine: Engine,
    /// Per derived measure: its result table and dimension columns.
    tables: Vec<(MeasureId, String, Vec<String>)>,
    /// Transactions that ended at or before this WAL position may already
    /// be in the load this was built from.
    replay_until: u64,
    /// When [`memory`] last measured it (none yet: at once).
    sized: Option<Instant>,
}

/// One model's share of a poll (`txns`, of relations `rels`), inside the
/// caller's worker transaction: skip what its recorded progress already
/// holds, (re)build its live state when it has none or the model changed,
/// and start the rest on its engine. Returns that round, whose results
/// [`finish`] writes with the model's progress; or `None` once the progress
/// is recorded here (nothing to compute, or a rebuild).
fn tick(
    mid: i64,
    name: &str,
    mut txns: Vec<pgoutput::Txn>,
    rels: &HashMap<u32, pgoutput::Relation>,
) -> Res<Option<InFlight>> {
    // Taken out for the poll and put back only on success: any error (or a
    // Postgres ERROR unwinding through here) drops it, and the next poll
    // rebuilds from the tables.
    let mut state = LIVE.with(|l| l.borrow_mut().remove(&mid));
    let (caught_up, progress) = Spi::connect(|c| -> Res<_> {
        let t = c.select(
            "SELECT confirmed_lsn IS NOT NULL OR last_applied_at IS NOT NULL, confirmed_lsn::text \
             FROM improv.sync_state WHERE model_id = $1",
            None,
            &[mid.into()],
        )?;
        let r = t.first();
        Ok((
            r.get::<bool>(1)? == Some(true),
            r.get::<String>(2)?.as_deref().and_then(pgoutput::parse_lsn),
        ))
    })?;
    // Applied (with the result writes) before a crash or a failed advance.
    if let Some(p) = progress {
        txns.retain(|t| t.end_lsn > p);
    }
    if !caught_up {
        // A new or reset model: everything before the slot is caught up by
        // one full recompute.
        ensure_replica_identity(mid)?;
        drop(state.take());
    }
    // A structural change (`define`, a new binding) bumps `model_version`
    // but may touch no bound row, so no decoded change would ever prompt a
    // rebuild: build the live state when there is none (after a worker
    // restart) or the version moved, so results always follow the model as
    // it is now. The load runs after the decode, so it already holds every
    // transaction in `txns`; re-applying them converges (see `live`).
    let version = model_version(mid)?;
    if state
        .as_ref()
        .is_none_or(|l| l.version != version || l.name != name)
    {
        if state.is_some() {
            log!("pg_improv sync: model {name}: rebuilding (model changed)");
        }
        let _ = lock_model(name)?;
        drop(state.take());
        let (l, n) = rebuild(mid, name)?;
        record(mid, n, None, Applied::Rebuild)?;
        state = l;
    }
    let (Some(first), Some(last)) = (txns.first(), txns.last()) else {
        memory(mid, state.as_mut())?;
        keep(mid, state);
        return Ok(None);
    };
    let (first, last) = (first.end_lsn, last.end_lsn);
    let mut how = Applied::Nothing;
    let changed = if txns.iter().any(|t| !t.changes.is_empty()) {
        // No lock while the engine runs: [`finish`] takes it, and checks the
        // version again under it, before it writes.
        let version = model_version(mid)?;
        let owner = super::owner::owner_of(mid)?;
        let touched = changed_rels(&txns);
        let applied = match state.as_mut() {
            Some(l) if l.version == version && l.name == name => {
                if owner_reads(mid, name, owner, Some(touched.clone()))? {
                    Err(OWNER_RLS)
                } else {
                    apply(mid, l, rels, &txns)?
                }
            }
            Some(_) => Err(Rebuild("model changed")),
            None => Err(Rebuild("no live state")),
        };
        match applied {
            Ok(Some(pending)) => {
                let live = state.take().ok_or("no live state to apply to")?;
                return Ok(Some(InFlight {
                    live,
                    pending,
                    owner,
                    touched,
                    first,
                    last,
                }));
            }
            Ok(None) => {
                how = Applied::Incremental;
                0
            }
            Err(why) => {
                how = Applied::Rebuild;
                if why != OWNER_RLS {
                    log!("pg_improv sync: model {name}: rebuilding ({})", why.0);
                }
                // Free the old engine before building one. The load runs
                // after the decode, so it already holds this batch.
                let _ = lock_model(name)?;
                drop(state.take());
                let (l, n) = rebuild(mid, name)?;
                state = l;
                n
            }
        }
    } else {
        0
    };
    record(mid, changed, Some(last), how)?;
    memory(mid, state.as_mut())?;
    keep(mid, state);
    Ok(None)
}

/// A model's batch whose engine round runs ([`Engine::submit`]): its live
/// state waits here for the reply, and the slot holds before `first` until
/// [`finish`] has written the results.
struct InFlight {
    live: Live,
    pending: Pending,
    /// The owner the batch was read for: another one rebuilds instead.
    owner: Option<pg_sys::Oid>,
    /// The relations it changed, whose privileges [`finish`] checks again.
    touched: Vec<i64>,
    /// The ends of the batch's first and last transactions.
    first: u64,
    last: u64,
}

/// At exit (a FATAL included), leave running engine rounds to die with the
/// process. `exit` runs this thread's destructors, and dropping a round's
/// engine joins its thread: a fast shutdown would wait out a slow round.
#[pg_guard]
unsafe extern "C-unwind" fn abandon_rounds(_code: std::ffi::c_int, _arg: pg_sys::Datum) {
    let _ = INFLIGHT.try_with(|f| {
        if let Ok(mut f) = f.try_borrow_mut() {
            std::mem::forget(std::mem::take(&mut *f));
        }
    });
}

fn busy() -> bool {
    INFLIGHT.with(|f| !f.borrow().is_empty())
}

/// Write the results of every in-flight round that has ended, each in its
/// own worker transaction.
fn finish_ready() {
    type Ended = (i64, InFlight, Result<Changes, EngineError>);
    let ended: Vec<Ended> = INFLIGHT.with(|f| {
        let mut f = f.borrow_mut();
        let replies: Vec<_> = f
            .iter()
            .filter_map(|(mid, x)| x.pending.try_reply().map(|r| (*mid, r)))
            .collect();
        replies
            .into_iter()
            .filter_map(|(mid, r)| f.remove(&mid).map(|x| (mid, x, r)))
            .collect()
    });
    for (mid, f, reply) in ended {
        let name = f.live.name.clone();
        let now = Instant::now();
        settle(mid, &name, in_txn(|| finish(mid, f, reply)), now);
        // The slot held before this batch: decode again, even with no new
        // WAL, so the next poll moves it on.
        PEEKED_TO.set(0);
    }
}

/// Write model `mid`'s round `f`, its engine's `reply`, in the caller's
/// worker transaction with the model's progress, as [`tick`] records a
/// batch: under the model's lock, and only if neither its version nor its
/// owner moved while the engine ran, and the owner may still read what the
/// batch changed (else it rebuilds, and the load holds the batch). Any
/// error drops the live state, so the next poll rebuilds.
fn finish(mid: i64, f: InFlight, reply: Result<Changes, EngineError>) -> Res<()> {
    let InFlight {
        live,
        owner,
        touched,
        last,
        ..
    } = f;
    let changes = reply?;
    let _ = lock_model(&live.name)?;
    let mut changed = 0;
    let same = model_version(mid)? == live.version && super::owner::owner_of(mid)? == owner;
    // Decoded rows bypass privileges and RLS: what the owner may read now.
    let (how, mut state) = if same && !owner_reads(mid, &live.name, owner, Some(touched))? {
        super::owner::as_role(owner, || write_changed(&live, &changes, &mut changed))?;
        (Applied::Incremental, Some(live))
    } else {
        if !same {
            log!(
                "pg_improv sync: model {}: rebuilding (model changed)",
                live.name
            );
        }
        let name = live.name.clone();
        drop(live);
        let (l, n) = rebuild(mid, &name)?;
        changed = n;
        (Applied::Rebuild, l)
    };
    record(mid, changed, Some(last), how)?;
    memory(mid, state.as_mut())?;
    keep(mid, state);
    Ok(())
}

/// After model `mid`'s apply: clear its backoff, or, when `r` failed, back
/// its retries off from `now`, and record and log the error.
fn settle(mid: i64, name: &str, r: Result<(), String>, now: Instant) {
    RETRY.with(|retry| {
        let mut retry = retry.borrow_mut();
        match &r {
            Ok(()) => {
                retry.remove(&mid);
            }
            Err(_) => {
                let wait = retry
                    .get(&mid)
                    .map_or(RETRY_FIRST, |(_, w)| (*w * 2).min(RETRY_MAX));
                retry.insert(mid, (now + wait, wait));
            }
        }
    });
    if let Err(e) = r {
        let _ = in_txn(|| {
            Spi::run_with_args(
                // It holds no live state now: no memory either.
                "UPDATE improv.sync_state SET last_error = $2, fold_bytes = NULL, \
                   engine_bytes = NULL WHERE model_id = $1",
                &[mid.into(), e.clone().into()],
            )?;
            Ok(())
        });
        log!("pg_improv sync: model {name}: {e}");
    }
}

/// Refuse a live state of `fold` + `engine` estimated bytes (`about`, or
/// `at least` before the engine is built) past `improv.max_model_memory`.
fn within_cap(fold: usize, engine: usize, about: &str) -> Res<()> {
    let cap = MAX_MODEL_MEMORY.get().max(0) as usize;
    let mb = |b: usize| b.div_ceil(1 << 20);
    if cap > 0 && mb(fold + engine) > cap {
        return Err(format!(
            "the live state needs {about} {} MB (fold state {} MB, engine {} MB), \
             over improv.max_model_memory = {cap} MB: raise it, or split the model",
            mb(fold + engine),
            mb(fold),
            mb(engine)
        )
        .into());
    }
    Ok(())
}

/// How often a model's live state is measured as it applies batches: a
/// measurement walks its cells and folds.
const SIZE_EVERY: Duration = Duration::from_secs(1);

/// Record live state `l`'s estimated memory in `improv.sync_state` (after a
/// rebuild, and at most every [`SIZE_EVERY`] as it applies), and refuse it
/// past `improv.max_model_memory`: the caller's transaction aborts, so the
/// model keeps no live state, and its `last_error` says why. Its retries
/// back off, as for any failing model.
fn memory(mid: i64, l: Option<&mut Live>) -> Res<()> {
    let Some(l) = l.filter(|l| l.sized.is_none_or(|t| t.elapsed() >= SIZE_EVERY)) else {
        return Ok(());
    };
    let fold = l.mapper.fold_bytes();
    // Dropped before the next apply, so that apply copies nothing.
    let snapshot = l.engine.snapshot()?;
    let engine =
        live::inputs_bytes(&l.model) + l.engine.estimated_bytes(l.model.inputs.len(), &snapshot);
    within_cap(fold, engine, "about")?;
    l.sized = Some(Instant::now());
    let as_i64 = |b: usize| i64::try_from(b).unwrap_or(i64::MAX);
    Spi::run_with_args(
        "UPDATE improv.sync_state SET fold_bytes = $2, engine_bytes = $3 WHERE model_id = $1",
        &[mid.into(), as_i64(fold).into(), as_i64(engine).into()],
    )?;
    Ok(())
}

/// Decoded rows bypass row-level security: a batch on a relation whose
/// rows RLS filters for the model's owner is applied by a rebuild, which
/// reads the tables as the owner.
const OWNER_RLS: Rebuild = Rebuild("row-level security filters a bound table for the owner");

/// The relations `txns` changed.
fn changed_rels(txns: &[pgoutput::Txn]) -> Vec<i64> {
    let mut v: Vec<i64> = txns
        .iter()
        .flat_map(|t| &t.changes)
        .flat_map(|c| match c {
            Message::Insert { rel, .. }
            | Message::Update { rel, .. }
            | Message::Delete { rel, .. } => vec![*rel],
            Message::Truncate { rels, .. } => rels.clone(),
            _ => Vec::new(),
        })
        .map(i64::from)
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Check that model `mid`'s owner may read every bound column of `rels`
/// (all its bound relations when `None`): decoded rows bypass privileges,
/// so the worker must not apply what the owner could not read. Returns
/// whether row-level security filters one of them for the owner.
fn owner_reads(
    mid: i64,
    name: &str,
    owner: Option<pg_sys::Oid>,
    rels: Option<Vec<i64>>,
) -> Res<bool> {
    let Some(owner) = owner else {
        return Ok(false);
    };
    // SAFETY: in the worker's transaction. A GRANT or REVOKE committed since
    // it began is applied to the catalog cache first: else the check passes
    // on the old grant, and the load or apply meets the new one.
    unsafe { pg_sys::AcceptInvalidationMessages() };
    let (denied, bound) = Spi::connect(|c| -> Res<_> {
        let t = c.select(
            "SELECT string_agg(DISTINCT format('%s.%I', b.rel, k.col), ', ') \
                      FILTER (WHERE NOT has_column_privilege($2, b.rel::oid, k.col, 'SELECT')), \
                    array_agg(DISTINCT b.rel::oid::int8) \
             FROM improv.binding b, LATERAL (SELECT b.value_col \
               UNION SELECT j.v FROM jsonb_each_text(b.dim_cols) j(n, v)) k(col) \
             WHERE b.model_id = $1 AND ($3::int8[] IS NULL OR b.rel::oid::int8 = ANY($3))",
            None,
            &[mid.into(), owner.into(), rels.into()],
        )?;
        let r = t.first();
        Ok((
            r.get::<String>(1)?,
            r.get::<Vec<i64>>(2)?.unwrap_or_default(),
        ))
    })?;
    if let Some(cols) = denied {
        let role = Spi::get_one_with_args::<String>("SELECT $1::regrole::text", &[owner.into()])?
            .unwrap_or_default();
        return Err(format!(
            "model {name} reads its tables as its owner, {role}, who may not read {cols}: \
             grant {role} SELECT on them, or give the model another owner"
        )
        .into());
    }
    Ok(bound
        .into_iter()
        .any(|r| super::owner::rls_applies(pg_sys::Oid::from(r as u32), owner)))
}

fn keep(mid: i64, state: Option<Live>) {
    if let Some(l) = state {
        LIVE.with(|m| m.borrow_mut().insert(mid, l));
    }
}

fn model_version(mid: i64) -> Res<i64> {
    Ok(Spi::get_one_with_args::<i64>(
        "SELECT tx FROM improv.model_version WHERE model_id = $1",
        &[mid.into()],
    )?
    .unwrap_or(0))
}

/// Map a batch to input-cell edits of live state `l` and start them on its
/// engine, returning the round; `Ok(Ok(None))` when the batch edits no
/// cell, and `Ok(Err(_))` when it needs a rebuild instead (then `l` is
/// stale: drop it). Dimension values with no item yet are minted first, in
/// this (the worker's) transaction; the engine keeps going when its plans
/// do not read the item lists that grew ([`Engine::serves`]).
fn apply(
    mid: i64,
    l: &mut Live,
    rels: &HashMap<u32, pgoutput::Relation>,
    txns: &[pgoutput::Txn],
) -> Res<Result<Option<Pending>, Rebuild>> {
    let new = l.mapper.unknown(rels, txns);
    if !new.is_empty() {
        for (cat, name, id) in mint(mid, new)? {
            l.mapper.add_item(cat, &name, id);
            l.model.add_item(id, cat, name);
        }
        if !l.engine.serves(&l.model)? {
            return Ok(Err(Rebuild("new item in a category a formula enumerates")));
        }
    }
    let edits = match l.mapper.map(&mut l.model, rels, txns, l.replay_until) {
        Ok(e) => e,
        Err(why) => return Ok(Err(why)),
    };
    pm::check_cell_budget(l.model.inputs.len(), MAX_CELLS.get().max(0) as usize)?;
    if edits.is_empty() {
        return Ok(Ok(None));
    }
    check_for_interrupts!();
    Ok(Ok(Some(l.engine.submit(edits)?)))
}

/// Write the result rows of the cells in `changes` (each from its old value
/// to its new one), adding the rows changed to `changed`.
fn write_changed(l: &Live, changes: &Changes, changed: &mut i64) -> Res<()> {
    for (target, table, dims) in &l.tables {
        let Some(cells) = changes.get(target) else {
            continue;
        };
        let mut was = MeasureValues::new();
        let mut now = MeasureValues::new();
        for c in cells {
            if let Some(v) = &c.old {
                was.insert(c.coord.clone(), v.clone());
            }
            if let Some(v) = &c.new {
                now.insert(c.coord.clone(), v.clone());
            }
        }
        *changed += write_results(
            table,
            dims,
            l.model.measures[target].value_type,
            &pm::result_rows(&l.model, *target, &was)?,
            &pm::result_rows(&l.model, *target, &now)?,
        )?;
    }
    Ok(())
}

/// Load model `mid` from its tables, compute every derived measure, and
/// write the result rows that differ from the tables. Returns the live state
/// (none for a model the live engine cannot serve) and the rows changed.
/// The tables are read and written as the model's owner.
fn rebuild(mid: i64, name: &str) -> Res<(Option<Live>, i64)> {
    let owner = super::owner::owner_of(mid)?;
    owner_reads(mid, name, owner, None)?;
    let mut model = super::trigger::load(mid, name.to_string(), true)?.model;
    // Everything the load saw committed before this position.
    let replay_until = Spi::get_one::<String>("SELECT pg_current_wal_insert_lsn()::text")?
        .as_deref()
        .and_then(pgoutput::parse_lsn)
        .ok_or("cannot read the WAL insert position")?;
    let mut mapper = live::Mapper::new(&model, bindings(mid)?);
    super::owner::as_role(owner, || seed_folds(&mut model, &mut mapper))?;
    // Before the engine: folds and input cells that alone fill the cap
    // build none.
    within_cap(mapper.fold_bytes(), live::inputs_bytes(&model), "at least")?;
    let version = model_version(mid)?;
    let targets = super::trigger::all_derived(&model);
    let (engine, snapshot) = start_engine(&model, &targets)?;
    let mut tables = Vec::with_capacity(targets.len());
    let mut changed = 0;
    super::owner::as_role(owner, || {
        write_all(
            mid,
            name,
            &model,
            &targets,
            &snapshot,
            &mut tables,
            &mut changed,
        )
    })?;
    super::policy::clear_stale(mid, name, &model)?;
    let l = Live {
        name: name.to_string(),
        version,
        model,
        mapper,
        engine,
        tables,
        replay_until,
        sized: None,
    };
    Ok((Some(l), changed))
}

/// Per derived measure in `targets`: ensure its result table, write the
/// rows that differ from `snapshot`, and note the table in `tables`.
fn write_all(
    mid: i64,
    name: &str,
    model: &Model,
    targets: &[MeasureId],
    snapshot: &Snapshot,
    tables: &mut Vec<(MeasureId, String, Vec<String>)>,
    changed: &mut i64,
) -> Res<()> {
    let empty = MeasureValues::new();
    for &target in targets {
        check_for_interrupts!();
        let measure = &model.measures[&target].name.0;
        pm::validate_name("measure", measure)?;
        let table = pm::result_table(name, measure);
        let dims = pm::dim_columns(model, target)?;
        let vt = model.measures[&target].value_type;
        ensure_table(mid, target, name, &table, &dims, vt)?;
        let new = pm::result_rows(model, target, snapshot.get(&target).map_or(&empty, |m| m))?;
        let old = read_results(&table, &dims, vt)?;
        *changed += write_results(&table, &dims, vt, &old, &new)?;
        tables.push((target, table, dims));
    }
    Ok(())
}

/// `Engine::new` with every Postgres-handled signal blocked, so the compute
/// thread it spawns inherits a mask that never runs a Postgres signal
/// handler off the worker's main thread.
fn start_engine(model: &Model, targets: &[MeasureId]) -> Res<(Engine, Snapshot)> {
    // SAFETY: sets this thread's signal mask to Postgres' BlockSig; restored
    // to the worker's usual mask (UnBlockSig) below, panic or not.
    unsafe { pg_sys::BackgroundWorkerBlockSignals() };
    let r = catch_unwind(AssertUnwindSafe(|| Engine::new(model, targets)));
    // SAFETY: as above.
    unsafe { pg_sys::BackgroundWorkerUnblockSignals() };
    match r {
        Ok(r) => Ok(r?),
        Err(_) => Err("improv engine panicked while starting".into()),
    }
}

/// Load each aggregated binding's fold state ([`live::seed_sql`]) into
/// `mapper`, and its cells into `model`. Each query reads its own snapshot,
/// which the mapper keeps to skip the transactions already in it.
// ponytail: a second scan of each aggregated relation per rebuild (the
// loader's GROUP BY, then this one); feed the loader from these rows if
// rebuilds of huge fact tables ever dominate.
fn seed_folds(model: &mut Model, mapper: &mut live::Mapper) -> Res<()> {
    for (rel, b) in mapper.aggregated() {
        check_for_interrupts!();
        let (Some(agg), dims) = (
            b.agg,
            b.dims.iter().map(|(_, c)| c.clone()).collect::<Vec<_>>(),
        ) else {
            continue;
        };
        type Coll = Option<(u32, bool, bool)>;
        let (name, oid, coll) = Spi::connect(|c| -> Res<(String, u32, Coll)> {
            let t = c.select(
                "SELECT $1::oid::regclass::text, a.atttypid::int8, \
                        nullif(a.attcollation, 0)::int8, co.collisdeterministic, \
                        a.attcollation IN ('\"C\"'::regcollation, '\"POSIX\"'::regcollation) \
                 FROM (SELECT) one \
                 LEFT JOIN pg_attribute a ON a.attrelid = $1::oid AND a.attname = $2 \
                   AND NOT a.attisdropped \
                 LEFT JOIN pg_collation co ON co.oid = a.attcollation",
                None,
                &[i64::from(rel).into(), b.value_col.clone().into()],
            )?;
            let r = t.first();
            let name = r
                .get::<String>(1)?
                .ok_or("an aggregated relation is gone")?;
            let oid = r
                .get::<i64>(2)?
                .ok_or("an aggregated value column is gone")?;
            let coll = match r.get::<i64>(3)? {
                Some(c) => Some((
                    id32(c)?,
                    r.get::<bool>(4)?.unwrap_or(true),
                    r.get::<bool>(5)?.unwrap_or(false),
                )),
                None => None,
            };
            Ok((name, id32(oid)?, coll))
        })?;
        if let Some(c) = coll {
            mapper.collate(b.measure, collation(c));
        }
        let sql = live::seed_sql(&name, &dims, &b.value_col, oid, agg);
        let n = dims.len();
        let (rows, snap) = Spi::connect(|c| -> Res<_> {
            let mut rows = Vec::new();
            let mut snap = None;
            for r in c.select(&sql, None, &[])? {
                if let Some(s) = r.get::<String>(n + 4)? {
                    snap = live::Snap::parse(&s);
                    continue;
                }
                let d = (1..=n)
                    .map(|i| r.get::<String>(i))
                    .collect::<Result<Vec<_>, _>>()?;
                rows.push((d, r.get::<String>(n + 1)?, req(&r, n + 2)?, req(&r, n + 3)?));
            }
            Ok((rows, snap.ok_or("the fold seed read no snapshot")?))
        })?;
        mapper
            .seed(model, b.measure, oid, &rows, snap)
            .map_err(|e| format!("seeding the fold of measure {}: {}", b.measure.0, e.0))?;
    }
    Ok(())
}

/// How the fold compares texts of collation `coll`: `C` and `POSIX`
/// (`bytewise`) by their bytes, another deterministic collation by
/// Postgres's `varstr_cmp`.
fn collation((coll, deterministic, bytewise): (u32, bool, bool)) -> live::Collation {
    if !deterministic {
        return live::Collation::Nondeterministic;
    }
    if bytewise {
        return live::Collation::Deterministic(Arc::new(|a: &str, b: &str| a.cmp(b)));
    }
    live::Collation::Deterministic(Arc::new(move |a: &str, b: &str| {
        // SAFETY: two valid buffers with their lengths (a text is under
        // 1 GB, so they fit a c_int), and a collation oid read from
        // pg_attribute; pgrx turns an ereport into a panic.
        let r = unsafe {
            pg_sys::varstr_cmp(
                a.as_ptr().cast(),
                a.len() as i32,
                b.as_ptr().cast(),
                b.len() as i32,
                pg_sys::Oid::from(coll),
            )
        };
        r.cmp(&0)
    }))
}

/// Model `mid`'s bindings, per relation oid.
fn bindings(mid: i64) -> Res<HashMap<u32, Vec<live::Binding>>> {
    type Row = (i64, i64, String, Vec<i64>, Vec<String>, Option<String>);
    let rows: Vec<Row> = Spi::connect(|c| -> Res<_> {
        c.select(
            // `agg` via to_jsonb: the column is newer than this query.
            "SELECT b.measure_id, b.rel::oid::int8, b.value_col, \
                    ARRAY(SELECT c.id FROM unnest(m.categories) WITH ORDINALITY u(cid, ord) \
                          JOIN improv.category c ON c.model_id = b.model_id AND c.id = u.cid \
                          ORDER BY u.ord), \
                    ARRAY(SELECT b.dim_cols ->> c.name \
                          FROM unnest(m.categories) WITH ORDINALITY u(cid, ord) \
                          JOIN improv.category c ON c.model_id = b.model_id AND c.id = u.cid \
                          ORDER BY u.ord), \
                    to_jsonb(b) ->> 'agg' \
             FROM improv.binding b \
             JOIN improv.measure m ON m.model_id = b.model_id AND m.id = b.measure_id \
             WHERE b.model_id = $1",
            None,
            &[mid.into()],
        )?
        .map(|r| {
            Ok((
                req(&r, 1)?,
                req(&r, 2)?,
                req(&r, 3)?,
                req(&r, 4)?,
                req(&r, 5)?,
                r.get(6)?,
            ))
        })
        .collect()
    })?;
    let mut out: HashMap<u32, Vec<live::Binding>> = HashMap::new();
    for (measure, rel, value_col, cats, cols, agg) in rows {
        let agg = match agg.as_deref() {
            None => None,
            Some(a) => Some(live::Agg::parse(a).ok_or_else(|| format!("unknown agg {a:?}"))?),
        };
        let dims = cats
            .into_iter()
            .map(|c| id32(c).map(improv_core_model::CategoryId))
            .zip(cols)
            .map(|(c, col)| c.map(|c| (c, col)))
            .collect::<Res<Vec<_>>>()?;
        out.entry(u32::try_from(rel)?)
            .or_default()
            .push(live::Binding {
                measure: MeasureId(id32(measure)?),
                value_col,
                dims,
                agg,
            });
    }
    Ok(out)
}

/// How a poll brought the results up to date, for `improv.status`'s counters.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Applied {
    Nothing,
    Incremental,
    Rebuild,
}

/// Record a poll's progress in the model's worker transaction; a batch
/// applied (or a rebuild) moves the model's `data_gen` and notifies its
/// listeners when it commits ([`super::data_moved`]).
fn record(mid: i64, changed: i64, lsn: Option<u64>, how: Applied) -> Res<()> {
    if changed > 0 || how != Applied::Nothing {
        super::data_moved(mid)?;
    }
    Spi::run_with_args(
        "UPDATE improv.sync_state SET last_applied_at = now(), last_error = NULL, \
           rows_applied = rows_applied + $2, \
           confirmed_lsn = COALESCE($3::pg_lsn, confirmed_lsn), \
           incremental_applies = incremental_applies + $4, rebuilds = rebuilds + $5 \
         WHERE model_id = $1",
        &[
            mid.into(),
            changed.into(),
            lsn.map(pgoutput::format_lsn).into(),
            i64::from(how == Applied::Incremental).into(),
            i64::from(how == Applied::Rebuild).into(),
        ],
    )?;
    Ok(())
}

/// Drop slot `slot` if it exists.
fn drop_slot(slot: &str) -> Res<()> {
    let exists = Spi::get_one_with_args::<bool>(
        "SELECT EXISTS (SELECT 1 FROM pg_replication_slots WHERE slot_name = $1)",
        &[slot.into()],
    )? == Some(true);
    if exists {
        Spi::run_with_args("SELECT pg_drop_replication_slot($1)", &[slot.into()])?;
    }
    Ok(())
}

/// Drop the slots queued in `improv.slot_to_drop` (0.10.0's per-model
/// slots, after an upgrade). Each drop needs a transaction that has not
/// written, so a failure (e.g. the slot is active) leaves it queued.
fn drop_queued_slots() -> Res<()> {
    let queued: Vec<String> = Spi::connect(|c| -> Res<_> {
        c.select("SELECT slot FROM improv.slot_to_drop", None, &[])?
            .map(|r| req(&r, 1))
            .collect()
    })?;
    for slot in queued {
        drop_slot(&slot)?;
        Spi::run_with_args(
            "DELETE FROM improv.slot_to_drop WHERE slot = $1",
            &[slot.into()],
        )?;
    }
    Ok(())
}
