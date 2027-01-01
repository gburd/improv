//! Persist an Improv `Model` to the embedded (SQLite-backed) Mentat store.
//!
//! The model is stored as datoms using the schema from IMPROV.txt
//! ("Mentat schema (steering version)"): categories, items, measures, and
//! input cells are first-class entities so the model is *queryable*, not an
//! opaque blob.
//!
//! Formulas and coordinates are stored as JSON strings (the AST/coordinate are
//! serialized with serde); everything else maps to native datom value types.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
// The attribute is only used inside #[cfg(test)] modules, so non-test
// coverage builds would otherwise warn that the feature is unused.
#![cfg_attr(coverage_nightly, allow(unused_features))]

use improv_core_model::{
    Category, CategoryId, Coordinate, Formula, Item, ItemId, Measure, MeasureId, MeasureKind,
    Model, Name, Value, ValueType,
};
use mentat::{InProgress, Store, TypedValue};
use std::collections::HashMap;

mod convert;
mod schema;

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("mentat error: {0}")]
    Mentat(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("data integrity: {0}")]
    Integrity(String),
    /// Another writer committed to the store after this handle's model was
    /// loaded; saving would clobber (and retract) its changes.
    #[error("conflict: {0}")]
    Conflict(String),
}

/// The store's high-water mark: the newest transaction that changed a datom
/// other than `:db/txInstant` (entid 3, a Mentat bootstrap constant), read
/// from the raw transaction log. Read from SQLite rather than
/// `Store::last_tx_id`, whose cached partition map never sees another
/// process's commits. Skipping `txInstant` ignores the no-op schema transact
/// every [`ModelStore::open`] performs, so a reader merely opening the store
/// does not count as a writer. Scans the log backwards by rowid, so it touches
/// only the latest transaction's rows.
const TX_HIGH_WATER_SQL: &str = "SELECT coalesce((SELECT tx FROM timelined_transactions \
     WHERE timeline = 0 AND a <> 3 ORDER BY rowid DESC LIMIT 1), 0)";

/// Why a measure loads as `#REF!` (see `Measure::mark_unreadable`).
const UNREADABLE: &str = "its stored formula nests too deeply to load";

const CONFLICT_MSG: &str =
    "the store was changed by another writer since it was loaded; reload and retry";

fn high_water(ip: &InProgress) -> Result<i64> {
    ip.transaction
        .query_row(TX_HIGH_WATER_SQL, [], |r| r.get(0))
        .map_err(|e| StoreError::Mentat(e.to_string()))
}

impl From<mentat::errors::MentatError> for StoreError {
    fn from(e: mentat::errors::MentatError) -> Self {
        StoreError::Mentat(e.to_string())
    }
}

pub type Result<T> = std::result::Result<T, StoreError>;

/// A store's access policies, as `improv policy set` stored them: Cedar
/// policy text, the groups as JSON, and the version (how many times they
/// were set or cleared). `improv_policy::Policies::parse` reads them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPolicies {
    pub version: i64,
    pub text: String,
    pub groups: String,
}

/// Upper bound on the number of datoms Improv puts in a single
/// `InProgress::transact` call.
///
/// Mentat's `insert_non_fts_searches` (`../mentat/db/src/db.rs`) splits one
/// transact's datoms into chunks of `SQLITE_LIMIT_VARIABLE_NUMBER /
/// bindings_per_statement` = `32766 / 6` = 5461, then asserts
/// `bindings_per_statement * count < max_vars`. For a *full* chunk that reads
/// `6 * 5461 < 32766`, which is false — so any transact carrying 5461 or more
/// datoms aborts the process with `Too many values: 6 * 5461 >= 32766`. It is a
/// hard `assert!`, not a `Result`, so it cannot be caught or retried; the only
/// fix on our side is to never hand Mentat that many datoms at once.
///
/// 2000 leaves ~2.7x headroom under 5461. The headroom is deliberate: a re-save
/// of an existing entity turns into a retraction plus an assertion for each
/// changed cardinality-one attribute, so the datom count Mentat actually sees
/// can exceed the count we emit.
const MAX_DATOMS_PER_TRANSACT: usize = 2000;

/// The datom count at which one transact aborts the process (see
/// `MAX_DATOMS_PER_TRANSACT`): `32766 / 6`.
///
/// Chunking keeps *groups* of entities under this, but it cannot help when ONE
/// entity is this wide by itself — an entity map is indivisible, so the widest
/// single entity is the hard floor on what a transact must carry. Improv has
/// exactly one entity kind whose width scales with model data:
/// `:measure/categories` is `:db.cardinality/many`, so a measure with N
/// categories emits N ref datoms (plus ~7 fixed attributes). `save_model`
/// therefore rejects an over-wide measure with `StoreError::Integrity` instead
/// of handing Mentat a transact that kills the process.
///
/// The ceiling applies *per attribute queue*, not per transact: Mentat's
/// transactor splits a transact's datoms into cardinality-many
/// (`SearchType::Exact`) and cardinality-one (`Inexact`) queues and calls
/// `insert_non_fts_searches` once per queue, each with its own chunking and its
/// own `assert!`. That is why a measure with 5460 categories saves even though
/// it emits 5467 datoms: 5460 land in the many-queue and 7 in the one-queue.
/// The binding constraint is the category count alone, so the guard checks that
/// and not the padded `datoms_per_entity` bound (checking the padded bound would
/// reject the 5454..=5460 category range, which is measurably fine today).
const MAX_DATOMS_PER_TRANSACT_QUEUE: usize = 32766 / 6;

/// Most `:measure/categories` refs one measure can carry and still be savable
/// (5460 — verified as the last good value by
/// `measure_at_the_single_entity_ceiling_round_trips`).
const MAX_CATEGORIES_PER_MEASURE: usize = MAX_DATOMS_PER_TRANSACT_QUEUE - 1;

/// Transact `entities` through `ip` in EDN vectors of at most
/// `MAX_DATOMS_PER_TRANSACT / datoms_per_entity` entities each, sharing the
/// underlying SQLite transaction with every other call made on the same
/// `InProgress` (a no-op if `entities` is empty).
///
/// `datoms_per_entity` is an *upper bound* on the attributes one element of
/// `entities` asserts (see `MAX_DATOMS_PER_TRANSACT` for why the bound matters).
///
/// Chunking happens *inside* the caller's `InProgress`: many `transact` calls,
/// still exactly one `commit()`, so `save_model` stays all-or-nothing — a
/// failure in chunk 7 of 24 rolls back chunks 1..7 along with every other step
/// of the save.
fn transact_group(
    ip: &mut InProgress<'_, '_>,
    datoms_per_entity: usize,
    entities: impl IntoIterator<Item = String>,
) -> Result<()> {
    let parts: Vec<String> = entities.into_iter().collect();
    // `.max(1)` only bites for an entity so wide it exceeds the whole budget by
    // itself; a single entity is indivisible, so one-per-transact is the best we
    // can do. That is NOT automatically under Mentat's real ceiling — an entity
    // wide enough to exceed MAX_DATOMS_PER_TRANSACT_QUEUE on its own still
    // aborts, which is why `save_model` guards the one entity kind whose width
    // is unbounded (`:measure/categories`) before it gets here.
    let per_chunk = (MAX_DATOMS_PER_TRANSACT / datoms_per_entity.max(1)).max(1);
    for batch in parts.chunks(per_chunk) {
        ip.transact(format!("[{}]", batch.join("\n")))?;
    }
    Ok(())
}

/// Most cells [`ModelStore::save_changes`] reads one seek at a time; past
/// it the save passes over every stored cell, so it needs the whole model.
pub const SEEK_SAVE_LIMIT: usize = 4096;

const VALUE_NUMBER: &str = "value-number";
const VALUE_BOOLEAN: &str = "value-boolean";
const VALUE_TEXT: &str = "value-text";

/// The `:cell/<attr>` a value of type `vt` is stored under (see
/// `convert::cell_edn`).
fn value_attr(vt: ValueType) -> &'static str {
    match vt {
        ValueType::Number | ValueType::Enum => VALUE_NUMBER,
        ValueType::Boolean => VALUE_BOOLEAN,
        ValueType::Text | ValueType::DateTime => VALUE_TEXT,
    }
}

/// Whether the existing file at `path` is a model store. Changes nothing in
/// it, where [`ModelStore::open`] makes a store of any SQLite file.
pub fn is_model(path: &str) -> Result<bool> {
    // Attached to an in-memory store: Mentat writes to any file it opens.
    let memory = Store::open("")?;
    let sqlite = memory.sqlite_ref();
    let found = sqlite
        .execute("ATTACH DATABASE ? AS file", [path])
        .and_then(|_| {
            sqlite.query_row(
                "SELECT EXISTS (SELECT 1 FROM file.idents WHERE v = ':category/id')",
                [],
                |r| r.get(0),
            )
        });
    found.or_else(|e| match e.to_string() {
        e if e.contains("no such table") || e.contains("not a database") => Ok(false),
        e => Err(StoreError::Mentat(e)),
    })
}

/// A model store backed by embedded Mentat (a single SQLite file, or `""` for
/// in-memory).
pub struct ModelStore {
    store: Store,
    /// The high-water as of this handle's last load or save; `save_model`
    /// refuses to commit if the store has moved past it. `None`: unchecked.
    loaded_tx: Option<i64>,
    /// The measures whose cells the last load read: `None` after a full load
    /// (or none), the dependency closure after [`ModelStore::load_partial`].
    /// `save_model` only retracts stored cells of these measures, so saving a
    /// partial model leaves every other measure's cells alone.
    loaded_scope: Option<std::collections::HashSet<MeasureId>>,
    /// Test-only: how many `(measure, coord)` rows the last `load_cells` query
    /// *returned* (not how many survived a Rust-side filter). Lets a test prove
    /// the enumeration itself is bounded by `load_partial`'s closure rather
    /// than by the size of the whole store.
    #[cfg(test)]
    cell_rows_returned: usize,
}

impl ModelStore {
    /// Open (or create) a store at `path`. Use `""` for an in-memory database.
    pub fn open(path: &str) -> Result<Self> {
        let mut store = Store::open(path)?;
        // Re-transacting an installed schema changes nothing, but Mentat
        // still scans the log for metadata changes: 0.2 s per open of a
        // 1M-cell store, paid by every GUI and TUI save.
        // shortcut: checks that each attribute exists, not its definition;
        // an attribute changed in place (never done yet) needs the transact.
        if !schema_installed(&store) {
            store.transact(schema::SCHEMA_EDN)?;
        }
        Ok(ModelStore {
            store,
            loaded_tx: None,
            loaded_scope: None,
            #[cfg(test)]
            cell_rows_returned: 0,
        })
    }

    /// Persist the entire model, atomically: either every category, item,
    /// measure, cell, view and meta-blob is durably saved, or (on any error)
    /// none of them are.
    ///
    /// Idempotent for identity-unique entities (categories/items/measures
    /// keyed by their id; cells keyed by measure+coord), so re-saving updates
    /// in place.
    ///
    /// Cells are diffed against the store, which ends up holding exactly
    /// `model.inputs`: unchanged cells add no datoms, and a stored cell the
    /// model lacks is retracted. After [`ModelStore::load_partial`] only the
    /// loaded closure's cells are diffed that way; cells of measures the load
    /// skipped are left as they are.
    ///
    /// Transacted in dependency order (categories, then items, then measures,
    /// then cells, then views, then meta) as several `InProgress::transact`
    /// calls sharing ONE underlying SQLite transaction (via
    /// `Store::begin_transaction`), so later lookup-refs resolve against
    /// earlier (still-uncommitted) writes in the same save. A single
    /// `ip.commit()` at the end makes the whole sequence all-or-nothing: if
    /// any step's EDN fails to transact, `?` returns before `commit()` runs
    /// and the dropped `InProgress` rolls back every prior step of this save.
    /// See `.agent/steering/AGENT_DATABASE_CONNECTIVITY.md` "Crash safety".
    ///
    /// Each step is further split into several `transact` calls of bounded
    /// datom count (see `MAX_DATOMS_PER_TRANSACT`), because Mentat aborts the
    /// process on a transact of 5461+ datoms. The extra calls are still inside
    /// the same single `InProgress`/`commit()`, so atomicity is unaffected.
    ///
    /// Optimistic concurrency: if this handle loaded (or saved) the model, the
    /// save fails with [`StoreError::Conflict`], writing nothing, when another
    /// writer has committed since. A handle that never loaded saves
    /// unconditionally.
    ///
    /// Chunking cannot rescue a *single* entity wider than that ceiling, so a
    /// measure with more than `MAX_CATEGORIES_PER_MEASURE` (5460) categories is
    /// rejected up front with `StoreError::Integrity` — a recoverable error
    /// instead of a killed process.
    pub fn save_model(&mut self, model: &Model) -> Result<()> {
        self.save(model, None, true)
    }

    /// [`ModelStore::save_changes`] of cells alone: only `cells` are read
    /// and written. A cell of a measure the store does not hold is an
    /// error, writing nothing.
    pub fn save_cells(&mut self, model: &Model, cells: &[(MeasureId, Coordinate)]) -> Result<()> {
        self.save(model, Some(cells), false)
    }

    /// Persist what changed since this handle's last load or save: each of
    /// `cells` is upserted to its value in `model.inputs` (an index seek on
    /// its `:cell/key`), or retracted if the model has none; with
    /// `structure`, every category, item, measure and view and the meta
    /// blob are written as `save_model` writes them, and those the model
    /// dropped are retracted, with a dropped measure's cells. No other cell
    /// is read, so the cost is O(cells + structure), never O(all cells).
    ///
    /// The caller names every cell it changed and sets `structure` if it
    /// changed anything else; naming an unchanged cell is harmless. Same
    /// atomicity and optimistic concurrency as `save_model`: one
    /// transaction, refused with [`StoreError::Conflict`] (writing nothing)
    /// if another writer committed since this handle loaded or saved.
    pub fn save_changes(
        &mut self,
        model: &Model,
        cells: &[(MeasureId, Coordinate)],
        structure: bool,
    ) -> Result<()> {
        // A seek per cell costs about four small queries; past a few
        // thousand cells one pass over every stored cell is cheaper (an
        // import, a refresh), and the full save writes the same result.
        // shortcut: a fixed count, not one measured against the store's size.
        if cells.len() > SEEK_SAVE_LIMIT {
            return self.save(model, None, true);
        }
        self.save(model, Some(cells), structure)
    }

    /// The one save path: every cell (`cells` = `None`) or just `cells`,
    /// and the structure if `structure`.
    fn save(
        &mut self,
        model: &Model,
        cells: Option<&[(MeasureId, Coordinate)]>,
        structure: bool,
    ) -> Result<()> {
        // IMMEDIATE: no other writer can commit between this check and ours.
        let mut ip = self.store.begin_transaction()?;
        if let Some(loaded) = self.loaded_tx {
            if high_water(&ip)? != loaded {
                return Err(StoreError::Conflict(CONFLICT_MSG.into()));
            }
        }

        if structure {
            // `datoms_per_entity` arguments below are upper bounds on the
            // attributes each `convert::*_edn` helper can emit for one entity.
            // :category/id + :category/name.
            transact_group(
                &mut ip,
                2,
                model.categories.values().map(convert::category_edn),
            )?;
            // :item/id + :item/name + :item/category.
            transact_group(&mut ip, 3, model.items.values().map(convert::item_edn))?;

            let mut measures = Vec::new();
            for m in model.measures.values() {
                measures.push(convert::measure_edn(m, model.sql_sources.get(&m.id))?);
            }
            // A measure is one indivisible entity, and `:measure/categories` is
            // cardinality-many, so its width is the only model-data-dependent width
            // in the schema. Chunking cannot split it: past the per-queue ceiling
            // Mentat aborts the process, so refuse the save with a recoverable error
            // instead (`ip` is dropped un-committed here, so nothing persists).
            let widest_categories = model
                .measures
                .values()
                .map(|m| m.categories.len())
                .max()
                .unwrap_or(0);
            if widest_categories > MAX_CATEGORIES_PER_MEASURE {
                let worst = model
                    .measures
                    .values()
                    .max_by_key(|m| m.categories.len())
                    .expect("non-empty: widest_categories > 0");
                return Err(StoreError::Integrity(format!(
                    "measure {} (\"{}\") has {} categories; a measure is a single \
                 indivisible entity and the store aborts on a transact carrying \
                 {} or more datoms for one attribute, so at most {} categories \
                 per measure can be saved",
                    worst.id.0,
                    worst.name.0,
                    widest_categories,
                    MAX_DATOMS_PER_TRANSACT_QUEUE,
                    MAX_CATEGORIES_PER_MEASURE,
                )));
            }
            // id, name, value-type, kind, formula, description, sql-source,
            // category-order, format, plus one :measure/categories datom per
            // category (cardinality-many); take the widest measure in this
            // model rather than guessing.
            transact_group(&mut ip, 9 + widest_categories, measures)?;
            retract_cleared(&mut ip, model)?;
        }

        // Diff the cells against what is stored, so the store's cells end up
        // exactly `model.inputs`: an unchanged cell is not re-asserted, a value
        // left under another type's attribute is retracted, and a stored cell
        // the model no longer has is retracted whole (it used to linger on
        // disk and come back on the next load).
        let mut diff = CellDiff::default();
        if let Some(cells) = cells {
            // Each cell once: a second diff would read the store before the first.
            let cells: std::collections::BTreeSet<_> = cells.iter().collect();
            for key @ (mid, coord) in cells {
                let coord_json = serde_json::to_string(coord)?;
                let ck = convert::cell_key(*mid, &coord_json);
                let old = stored_cell(&ip, &ck)?;
                diff.cell(*mid, &coord_json, &ck, old, model.inputs.get(key))?;
            }
        } else {
            let mut stored = stored_cells(&ip)?;
            for ((mid, coord), val) in model.inputs.iter() {
                let coord_json = serde_json::to_string(coord)?;
                let key = convert::cell_key(*mid, &coord_json);
                diff.cell(*mid, &coord_json, &key, stored.remove(&key), Some(val))?;
            }
            for (key, old) in stored {
                // A partial load never saw this measure's cells: not ours to drop.
                if let Some(scope) = &self.loaded_scope {
                    let mid = key.split_once("::").and_then(|(m, _)| m.parse().ok());
                    if !mid.is_some_and(|m| scope.contains(&MeasureId(m))) {
                        continue;
                    }
                }
                diff.cell(MeasureId(0), "", &key, Some(old), None)?;
            }
        }
        diff.transact(&mut ip)?;

        if structure {
            let mut views = Vec::new();
            for v in model.views.values() {
                let json = serde_json::to_string(v)?;
                views.push(format!(
                    "{{:view/id {} :view/json {}}}",
                    v.id.0,
                    convert::edn_str_pub(&json)
                ));
            }
            // :view/id + :view/json.
            transact_group(&mut ip, 2, views)?;

            // Drop what the model no longer has (an undone add, a delete): only
            // cells were diffed before, so a dropped measure, view, item or
            // category came back on the next load. A partial load still loads
            // all four in full, so absence here means deleted. Views and measures
            // first, so nothing kept refers to a dropped item or category.
            if cells.is_some() {
                // Only a full save diffs every cell, which drops these.
                retract_cells_of_dropped_measures(&mut ip, model)?;
            }
            retract_dropped(&mut ip, "view", 2, |id| {
                model.views.contains_key(&improv_core_model::ViewId(id))
            })?;
            // A measure is one indivisible entity of unknown stored width: one
            // per transact (drops are rare: an undo or a delete).
            retract_dropped(&mut ip, "measure", MAX_DATOMS_PER_TRANSACT, |id| {
                model.measures.contains_key(&MeasureId(id))
            })?;
            retract_dropped(&mut ip, "item", 3, |id| {
                model.items.contains_key(&improv_core_model::ItemId(id))
            })?;
            retract_dropped(&mut ip, "category", 2, |id| {
                model.categories.contains_key(&CategoryId(id))
            })?;

            // Singleton meta: external function defs + external-call measures +
            // what-if scenarios, each as a JSON blob on one entity (only if any
            // are non-empty, or one is stored that the model emptied: skipping
            // that write brought an undone LAMBDA back).
            let stored_meta = rel_on(&ip, "[:find ?e :where [?e :meta/singleton 1]]")?;
            if !model.external_fns.is_empty()
                || !model.external_calls.is_empty()
                || !model.scenarios.is_empty()
                || !model.lambdas.is_empty()
                || !stored_meta.is_empty()
            {
                let fns_json = serde_json::to_string(&model.external_fns)?;
                let calls_json = serde_json::to_string(&model.external_calls)?;
                let scen_json = serde_json::to_string(&model.scenarios)?;
                let lambdas_json = improv_core_model::json::to_string(&model.lambdas)?;
                let edn = format!(
                "[{{:meta/singleton 1 :meta/external-fns {} :meta/external-calls {} :meta/scenarios {} :meta/lambdas {}}}]",
                convert::edn_str_pub(&fns_json),
                convert::edn_str_pub(&calls_json),
                convert::edn_str_pub(&scen_json),
                convert::edn_str_pub(&lambdas_json),
            );
                ip.transact(edn)?;
            }
        }

        // Read before commit, under our write lock, so a writer racing in right
        // after the commit is never mistaken for our own transaction.
        let new_tx = high_water(&ip)?;
        ip.commit()?;
        self.loaded_tx = Some(new_tx);
        Ok(())
    }

    /// The store's latest transaction id, read live from SQLite (so it sees
    /// other processes' commits).
    pub fn tx_high_water(&mut self) -> Result<i64> {
        high_water(&self.store.begin_read()?.in_progress)
    }

    /// The high-water this handle last loaded or saved at (`None` if it has
    /// done neither). Callers that reopen the store for each save carry it
    /// across handles with [`ModelStore::set_loaded_tx`].
    pub fn loaded_tx(&self) -> Option<i64> {
        self.loaded_tx
    }

    /// Adopt `tx` (an earlier handle's [`ModelStore::loaded_tx`]) as the base
    /// `save_model` checks against. `None` saves unconditionally.
    pub fn set_loaded_tx(&mut self, tx: Option<i64>) {
        self.loaded_tx = tx;
    }

    /// The stored access policies, `None` when none are set. Kept apart
    /// from the model: [`ModelStore::load_model`] does not read them and no
    /// save of a model changes them.
    pub fn load_policies(&mut self) -> Result<Option<StoredPolicies>> {
        let rows = self.rel(
            "[:find ?v ?t ?g :where [?e :policy/singleton 1] [?e :policy/version ?v] \
             [?e :policy/text ?t] [?e :policy/groups ?g]]",
        )?;
        let Some(row) = rows.first() else {
            return Ok(None);
        };
        Ok(Some(StoredPolicies {
            version: convert::as_i64(&row[0])?,
            text: convert::as_string(&row[1])?,
            groups: convert::as_string(&row[2])?,
        }))
    }

    /// The policies' version: how many times they were set or cleared (0:
    /// never).
    pub fn policy_version(&mut self) -> Result<i64> {
        let v =
            self.scalar("[:find ?v . :where [?e :policy/singleton 1] [?e :policy/version ?v]]")?;
        v.map_or(Ok(0), |v| convert::as_i64(&v))
    }

    /// Set the access policies (text and groups JSON, as checked by the
    /// caller), or clear them with `None`, in one transaction that also
    /// moves their version on. Returns the new version.
    pub fn save_policies(&mut self, policies: Option<(&str, &str)>) -> Result<i64> {
        let mut ip = self.store.begin_transaction()?;
        let current = self.loaded_tx == Some(high_water(&ip)?);
        let stored = rel_on(
            &ip,
            "[:find ?e ?v :where [?e :policy/singleton 1] [?e :policy/version ?v]]",
        )?;
        let version = match stored.first() {
            Some(row) => convert::as_i64(&row[1])? + 1,
            None => 1,
        };
        match policies {
            Some((text, groups)) => ip.transact(format!(
                "[{{:policy/singleton 1 :policy/version {version} :policy/text {} :policy/groups {}}}]",
                convert::edn_str_pub(text),
                convert::edn_str_pub(groups)
            ))?,
            None => {
                let mut tx = format!("[{{:policy/singleton 1 :policy/version {version}}}");
                for attr in ["text", "groups"] {
                    let q = format!(
                        "[:find ?e ?v :where [?e :policy/singleton 1] [?e :policy/{attr} ?v]]"
                    );
                    for row in rel_on(&ip, &q)? {
                        tx += &format!(
                            " [:db/retract {} :policy/{attr} {}]",
                            convert::as_entid(&row[0])?,
                            convert::stored_value_edn(&row[1])?
                        );
                    }
                }
                ip.transact(tx + "]")?
            }
        };
        let new_tx = high_water(&ip)?;
        ip.commit()?;
        // Our own write: a save from this handle's load stays unconflicted,
        // unless another writer had already moved the store past that load.
        if current {
            self.loaded_tx = Some(new_tx);
        }
        Ok(version)
    }

    /// Re-read the model after a [`StoreError::Conflict`]; same as
    /// [`ModelStore::load_model`].
    pub fn reload_model(&mut self) -> Result<Model> {
        self.load_model()
    }

    /// Reconstruct the model by querying the store.
    pub fn load_model(&mut self) -> Result<Model> {
        self.load(None)
    }

    /// Load a model containing only the categories/items/measures/cells that
    /// an operation over `measure_ids` actually needs: `measure_ids` plus
    /// their transitive dependency closure (`Model::measure_dependency_closure`
    /// — every measure reachable via a `Derived` formula or an external-call's
    /// `arg_measures`). Views/scenarios/external-fn defs/meta are still loaded
    /// in full (they're small, bounded by model *shape* not data volume, not
    /// data-scale-sensitive like cells are).
    ///
    /// This is the "windowed" load recommended in
    /// `.agent/steering/AGENT_OUT_OF_CORE_DESIGN.md` §4: `engine::dataflow::
    /// evaluate`/`engine::session::Engine::new` need ZERO changes, because they
    /// already only touch whatever is in the `Model` they're handed — the gap
    /// was purely that `load_model` always loaded every cell of every measure
    /// regardless of what the caller needed. Categories/items/measures are
    /// still loaded in full too (their volume scales with model *shape*, which
    /// is the cheap part; only `load_cells`, whose volume scales with *data*,
    /// is filtered). A single operation whose formula-dependency closure is a
    /// bounded subset of a huge model can now avoid paying for every other
    /// measure's cells — it does NOT help an operation that touches the whole
    /// model by definition (e.g. a grand total over everything).
    ///
    /// The cell filter is applied *in the store*: `load_cells` binds `?mid` to
    /// exactly the closure's measure ids with `ground`, so the query returns
    /// rows only for those measures — no row is materialized or returned for a
    /// cell outside the closure. See `load_cells` for the one residual cost
    /// this does NOT remove (SQLite still scans the cell datom slices inside
    /// the query; only the returned row set is closure-bounded).
    ///
    /// Saving the result with [`ModelStore::save_model`] writes the closure's
    /// cells and leaves every other measure's cells alone.
    pub fn load_partial(&mut self, measure_ids: &[MeasureId]) -> Result<Model> {
        self.load(Some(measure_ids))
    }

    /// The one load path: every cell (`roots` = `None`), or those of `roots`
    /// and what they depend on. All its queries run in one read transaction,
    /// so a save that commits meanwhile is seen whole or not at all.
    fn load(&mut self, roots: Option<&[MeasureId]>) -> Result<Model> {
        let ip = self.store.begin_read()?.in_progress;
        let tx = high_water(&ip)?;
        let mut model = Model::new();
        load_categories(&ip, &mut model)?;
        load_items(&ip, &mut model)?;
        load_measures(&ip, &mut model)?;
        load_views(&ip, &mut model)?;
        load_meta(&ip, &mut model)?; // external_calls, for the closure walk
        let closure = roots.map(|r| model.measure_dependency_closure(r));
        let _returned = load_cells(&ip, &mut model, closure.as_ref())?;
        drop(ip);
        fit_categories_to_cells(&mut model);
        #[cfg(test)]
        {
            self.cell_rows_returned = _returned;
        }
        self.loaded_tx = Some(tx);
        self.loaded_scope = closure;
        Ok(model)
    }

    fn scalar(&self, query: &str) -> Result<Option<TypedValue>> {
        scalar_on(&self.store, query)
    }

    fn rel(&self, query: &str) -> Result<Vec<Vec<TypedValue>>> {
        rel_on(&self.store, query)
    }
}

// --- load: query each entity kind ---

fn load_categories(q: &impl mentat::Queryable, model: &mut Model) -> Result<()> {
    let query = "[:find ?id ?name :where [?e :category/id ?id] [?e :category/name ?name]]";
    for row in rel_on(q, query)? {
        let id = CategoryId(convert::as_u32(&row[0])?);
        let name = convert::as_string(&row[1])?;
        model.categories.insert(
            id,
            Category {
                id,
                name: Name(name),
                items: Vec::new(),
            },
        );
    }
    Ok(())
}

fn load_items(q: &impl mentat::Queryable, model: &mut Model) -> Result<()> {
    let query = "[:find ?id ?cat ?name :where \
              [?e :item/id ?id] \
              [?e :item/category ?c] [?c :category/id ?cat] \
              [?e :item/name ?name]]";
    for row in rel_on(q, query)? {
        let id = ItemId(convert::as_u32(&row[0])?);
        let category = CategoryId(convert::as_u32(&row[1])?);
        let name = convert::as_string(&row[2])?;
        model.items.insert(
            id,
            Item {
                id,
                category,
                name: Name(name),
            },
        );
        if let Some(c) = model.categories.get_mut(&category) {
            c.items.push(id);
        }
    }
    // A query returns its rows in no order, and the item order is what
    // PREV, LAST and NPV walk: by id, as the other stores load it.
    for c in model.categories.values_mut() {
        c.items.sort_unstable();
    }
    Ok(())
}

fn load_measures(q: &impl mentat::Queryable, model: &mut Model) -> Result<()> {
    // Required fields only; optional formula/description fetched per measure.
    let query = "[:find ?id ?name ?vt ?kind :where \
              [?e :measure/id ?id] \
              [?e :measure/name ?name] \
              [?e :measure/value-type ?vt] \
              [?e :measure/kind ?kind]]";
    for row in rel_on(q, query)? {
        let id = MeasureId(convert::as_u32(&row[0])?);
        let name = convert::as_string(&row[1])?;
        let value_type = convert::value_type_from_kw(&convert::as_string(&row[2])?)?;
        let kind_kw = convert::as_string(&row[3])?;

        let mut unreadable = false;
        let kind = match kind_kw.as_str() {
            "input" => MeasureKind::Input,
            "derived" => {
                let formula_json = scalar_string(
                    q,
                    &format!(
                        "[:find ?f . :where [?e :measure/id {}] [?e :measure/formula ?f]]",
                        id.0
                    ),
                )?
                .ok_or_else(|| {
                    StoreError::Integrity(format!("derived measure {} has no formula", id.0))
                })?;
                match Formula::from_json(&formula_json)? {
                    Some(f) => MeasureKind::Derived(f),
                    None => {
                        unreadable = true;
                        MeasureKind::Input
                    }
                }
            }
            other => {
                return Err(StoreError::Integrity(format!(
                    "unknown measure kind {other}"
                )))
            }
        };

        let description = scalar_string(
            q,
            &format!(
                "[:find ?d . :where [?e :measure/id {}] [?e :measure/description ?d]]",
                id.0
            ),
        )?;

        let categories = load_measure_categories(q, id)?;

        // A format this release cannot read (a later one's) is shown as
        // General rather than refusing the model: it is presentation only.
        let format = scalar_string(
            q,
            &format!(
                "[:find ?f . :where [?e :measure/id {}] [?e :measure/format ?f]]",
                id.0
            ),
        )?
        .and_then(|json| serde_json::from_str(&json).ok());

        // SQL-source metadata (Phase 7), if this measure is SQL-backed.
        if let Some(json) = scalar_string(
            q,
            &format!(
                "[:find ?s . :where [?e :measure/id {}] [?e :measure/sql-source ?s]]",
                id.0
            ),
        )? {
            let src: improv_core_model::SqlSource = serde_json::from_str(&json)?;
            model.sql_sources.insert(id, src);
        }

        let mut measure = Measure {
            id,
            name: Name(name),
            value_type,
            categories,
            kind,
            description,
            format,
        };
        if unreadable {
            measure.mark_unreadable(UNREADABLE);
        }
        model.measures.insert(id, measure);
    }
    Ok(())
}

fn load_measure_categories(
    q: &impl mentat::Queryable,
    measure: MeasureId,
) -> Result<Vec<CategoryId>> {
    let query = format!(
        "[:find ?cat :where \
         [?e :measure/id {}] [?e :measure/categories ?c] [?c :category/id ?cat]]",
        measure.0
    );
    let refs = rel_on(q, &query)?
        .iter()
        .map(|row| Ok(CategoryId(convert::as_u32(&row[0])?)))
        .collect::<Result<std::collections::BTreeSet<_>>>()?;
    // `:measure/categories` is a set; the saved order lists all of it.
    // Releases before 0.15.1 did not retract the category a measure had
    // left, so a ref the order lacks is stale, not the measure's. A
    // store older than the order loads sorted by id.
    let order = format!(
        "[:find ?o . :where [?e :measure/id {}] [?e :measure/category-order ?o]]",
        measure.0
    );
    Ok(match scalar_string(q, &order)? {
        Some(json) => serde_json::from_str::<Vec<CategoryId>>(&json)?
            .into_iter()
            .filter(|c| refs.contains(c))
            .collect(),
        None => refs.into_iter().collect(),
    })
}

/// Take the categories off an input measure that none of its cells has.
///
/// A release before 0.15.1 did not retract a category that a measure left,
/// so it read the measure back with it, and its next save wrote that as the
/// measure's own (see [`load_measure_categories`] for a file without that
/// save). No cell fits such a measure: it shows blank, and a structural
/// change in improv-server deletes cells that do not fit.
fn fit_categories_to_cells(model: &mut Model) {
    use std::collections::hash_map::Entry;
    // Each measure's first cell, while its cells agree on too few categories.
    let mut narrow: std::collections::HashMap<MeasureId, Option<&Coordinate>> = Default::default();
    for (m, at) in model.inputs.keys() {
        let wide = model.measures.get(m).filter(|m| m.is_input());
        let fits = wide.is_none_or(|m| at.dims.len() >= m.categories.len());
        match narrow.entry(*m) {
            Entry::Vacant(e) => drop(e.insert((!fits).then_some(at))),
            Entry::Occupied(mut e) => {
                let same = |first: &Coordinate| first.dims.keys().eq(at.dims.keys());
                if !e.get().is_some_and(same) {
                    e.insert(None);
                }
            }
        }
    }
    let narrow: Vec<(MeasureId, Coordinate)> = narrow
        .into_iter()
        .filter_map(|(m, at)| Some((m, at?.clone())))
        .collect();
    for (m, at) in narrow {
        let Some(m) = model.measures.get_mut(&m) else {
            continue;
        };
        if at.dims.keys().all(|c| m.categories.contains(c)) {
            m.categories.retain(|c| at.dims.contains_key(c));
        }
    }
}

/// Load the cells of the measures in `filter` (`None`: all). Returns how
/// many rows the queries returned.
fn load_cells(
    q: &impl mentat::Queryable,
    model: &mut Model,
    filter: Option<&std::collections::HashSet<MeasureId>>,
) -> Result<usize> {
    // One query per typed value attribute (three in all), each returning
    // (measure id, coord, value) rows, so the load is O(value types)
    // queries, not O(cells). It used to be one query for (mid, coord) and
    // then one `q_once` per cell for its value: 100k cells took ~290 s.
    //
    // The measure filter is applied IN the query, not in this loop: with a
    // `filter`, `?mid` is `ground`-bound to exactly the closure's measure
    // ids, so the store returns rows only for those measures. Nothing
    // proportional to the rest of the model's cells is materialized or
    // returned.
    //
    // Residual cost, stated plainly: the returned row set and all per-row
    // work are bounded by the closure, but Mentat plans either shape as a
    // scan of the `:cell/measure` / `:cell/coord` datom slices (`SEARCH ...
    // USING COVERING INDEX idx_datoms_aevt (a=?)`, verified with
    // `Store::q_explain`), so inside SQLite the query still walks every
    // cell datom. Making the scan itself seek-bounded needs a Mentat/schema
    // change (an AVET-indexed `:cell/measure` usable as a leading index
    // column), not a query rewrite.
    let ground = match filter {
        None => String::new(),
        Some(keep) if keep.is_empty() => {
            // `ground` rejects an empty collection, and an empty closure
            // needs no cells: skip the queries entirely.
            return Ok(0);
        }
        Some(keep) => {
            // Sorted so the query text is stable/reproducible.
            let mut ids: Vec<u32> = keep.iter().map(|m| m.0).collect();
            ids.sort_unstable();
            let ids: Vec<String> = ids.iter().map(|id| id.to_string()).collect();
            format!("[(ground [{}]) [?mid ...]] ", ids.join(" "))
        }
    };
    let mut returned = 0;
    for attr in [VALUE_NUMBER, VALUE_BOOLEAN, VALUE_TEXT] {
        let query = format!(
            "[:find ?mid ?coord ?v :where {ground}\
             [?m :measure/id ?mid] [?e :cell/measure ?m] \
             [?e :cell/coord ?coord] [?e :cell/{attr} ?v]]"
        );
        let rows = rel_on(q, &query)?;
        returned += rows.len();
        for row in rows {
            let mid = MeasureId(convert::as_u32(&row[0])?);
            let vt = model
                .measures
                .get(&mid)
                .map(|m| m.value_type)
                .ok_or_else(|| {
                    StoreError::Integrity(format!("cell for unknown measure {mid:?}"))
                })?;
            let coord: Coordinate = serde_json::from_str(&convert::as_string(&row[1])?)?;
            let value = match (attr, vt) {
                (VALUE_NUMBER, ValueType::Enum) => Value::Enum(convert::as_f64(&row[2])? as u32),
                (VALUE_NUMBER, _) => Value::Number(convert::as_f64(&row[2])?),
                (VALUE_BOOLEAN, _) => Value::Boolean(convert::as_bool(&row[2])?),
                (_, ValueType::DateTime) => {
                    let text = convert::as_string(&row[2])?;
                    match chrono::DateTime::parse_from_rfc3339(&text) {
                        Ok(dt) => Value::DateTime(dt.with_timezone(&chrono::Utc)),
                        Err(_) => Value::Text(text),
                    }
                }
                _ => Value::Text(convert::as_string(&row[2])?),
            };
            // A cell carries one value attribute, but a store written
            // before re-saves retracted the old one may hold several: the
            // attribute matching the measure's declared type wins.
            let key = (mid, coord);
            if attr == value_attr(vt) || !model.inputs.contains_key(&key) {
                model.inputs.insert(key, value);
            }
        }
    }
    Ok(returned)
}

fn load_views(q: &impl mentat::Queryable, model: &mut Model) -> Result<()> {
    let query = "[:find ?json :where [?e :view/id _] [?e :view/json ?json]]";
    for row in rel_on(q, query)? {
        let json = convert::as_string(&row[0])?;
        let v: improv_core_model::View = serde_json::from_str(&json)?;
        model.views.insert(v.id, v);
    }
    Ok(())
}

fn load_meta(q: &impl mentat::Queryable, model: &mut Model) -> Result<()> {
    if let Some(json) = scalar_string(
        q,
        "[:find ?j . :where [?e :meta/singleton 1] [?e :meta/external-fns ?j]]",
    )? {
        model.external_fns = serde_json::from_str(&json)?;
    }
    if let Some(json) = scalar_string(
        q,
        "[:find ?j . :where [?e :meta/singleton 1] [?e :meta/external-calls ?j]]",
    )? {
        model.external_calls = serde_json::from_str(&json)?;
    }
    if let Some(json) = scalar_string(
        q,
        "[:find ?j . :where [?e :meta/singleton 1] [?e :meta/scenarios ?j]]",
    )? {
        model.scenarios = serde_json::from_str(&json)?;
    }
    if let Some(json) = scalar_string(
        q,
        "[:find ?j . :where [?e :meta/singleton 1] [?e :meta/lambdas ?j]]",
    )? {
        model.lambdas = improv_core_model::json::from_str(&json)?;
    }
    Ok(())
}

fn scalar_on(q: &impl mentat::Queryable, query: &str) -> Result<Option<TypedValue>> {
    let out = q.q_once(query, None)?;
    let s = out
        .results
        .into_scalar()
        .map_err(|e| StoreError::Mentat(e.to_string()))?;
    Ok(s.and_then(|b| b.into_scalar()))
}

fn scalar_string(q: &impl mentat::Queryable, query: &str) -> Result<Option<String>> {
    match scalar_on(q, query)? {
        Some(tv) => Ok(Some(convert::as_string(&tv)?)),
        None => Ok(None),
    }
}

/// Retract every stored `kind` entity (`:<kind>/id`) whose id `keep`
/// rejects, inside the caller's transaction. `datoms` bounds one entity's
/// datoms, for chunking.
fn retract_dropped(
    ip: &mut InProgress<'_, '_>,
    kind: &str,
    datoms: usize,
    keep: impl Fn(u32) -> bool,
) -> Result<()> {
    let rows = rel_on(ip, &format!("[:find ?e ?id :where [?e :{kind}/id ?id]]"))?;
    let mut gone = Vec::new();
    for row in rows {
        if !keep(convert::as_u32(&row[1])?) {
            gone.push(format!(
                "[:db/retractEntity {}]",
                convert::as_entid(&row[0])?
            ));
        }
    }
    transact_group(ip, datoms, gone)
}

/// Retract what a stored measure has and the model's no longer does: its
/// format, description, SQL source, and the categories it left. Writing a
/// measure only asserts what it has, so these came back on the next load.
///
/// Each query reads one attribute and the rows are matched here: joined in
/// the query, 6,000 category refs took 8 s of every structural save.
fn retract_cleared(ip: &mut InProgress<'_, '_>, model: &Model) -> Result<()> {
    let ids = |attr: &str| -> Result<HashMap<i64, u32>> {
        rel_on(ip, &format!("[:find ?e ?id :where [?e {attr} ?id]]"))?
            .iter()
            .map(|r| Ok((convert::as_entid(&r[0])?, convert::as_u32(&r[1])?)))
            .collect()
    };
    let (measures, categories) = (ids(":measure/id")?, ids(":category/id")?);
    let measure = |e: i64| model.measures.get(&MeasureId(*measures.get(&e)?));

    let mut gone = Vec::new();
    for attr in ["format", "description", "sql-source"] {
        let has = |m: &Measure| match attr {
            "format" => m.format.is_some(),
            "description" => m.description.is_some(),
            _ => model.sql_sources.contains_key(&m.id),
        };
        for row in rel_on(ip, &format!("[:find ?e ?v :where [?e :measure/{attr} ?v]]"))? {
            let e = convert::as_entid(&row[0])?;
            if measure(e).is_some_and(|m| !has(m)) {
                let v = convert::stored_value_edn(&row[1])?;
                gone.push(format!("[:db/retract {e} :measure/{attr} {v}]"));
            }
        }
    }
    // A dropped measure's categories too: retracting the entity puts all of
    // them in one transact, and a file written before they were retracted
    // here can hold more than Mentat takes (MAX_DATOMS_PER_TRANSACT_QUEUE).
    for row in rel_on(ip, "[:find ?e ?c :where [?e :measure/categories ?c]]")? {
        let (e, c) = (convert::as_entid(&row[0])?, convert::as_entid(&row[1])?);
        let kept = measure(e)
            .zip(categories.get(&c))
            .is_some_and(|(m, c)| m.categories.contains(&CategoryId(*c)));
        if !kept {
            gone.push(format!("[:db/retract {e} :measure/categories {c}]"));
        }
    }
    transact_group(ip, 1, gone)
}

/// Whether every attribute `SCHEMA_EDN` defines is in `store`'s schema, as
/// the file holds it now (another program may have installed them). A read
/// error reads as not installed, so the open installs them again.
fn schema_installed(store: &Store) -> bool {
    use mentat::HasSchema;
    let Ok(installed) = store.current_schema() else {
        return false;
    };
    schema::SCHEMA_EDN.split(":db/ident :").skip(1).all(|rest| {
        let ident = rest.split_whitespace().next().unwrap_or_default();
        ident.split_once('/').is_some_and(|(ns, name)| {
            installed
                .get_entid(&mentat::Keyword::namespaced(ns, name))
                .is_some()
        })
    })
}

/// Retract the cells of every stored measure `model` dropped: one index
/// seek per measure on the `:cell/measure` ref, then each cell whole.
fn retract_cells_of_dropped_measures(ip: &mut InProgress<'_, '_>, model: &Model) -> Result<()> {
    let mut gone = Vec::new();
    for row in rel_on(ip, "[:find ?e ?id :where [?e :measure/id ?id]]")? {
        if model
            .measures
            .contains_key(&MeasureId(convert::as_u32(&row[1])?))
        {
            continue;
        }
        let m = convert::as_entid(&row[0])?;
        for c in rel_on(ip, &format!("[:find ?c :where [?c :cell/measure {m}]]"))? {
            gone.push(format!("[:db/retractEntity {}]", convert::as_entid(&c[0])?));
        }
    }
    // Key, measure, coord and a value or two (an old store may hold several).
    transact_group(ip, 6, gone)
}

/// A stored cell entity, as `save_model` needs it to diff or retract it.
struct StoredCell {
    e: i64,
    /// The `:cell/measure` ref's entity id.
    measure: i64,
    coord: String,
    /// (value attribute, EDN literal) for each typed value the entity holds.
    values: Vec<(&'static str, String)>,
}

/// The cell datoms one save transacts: what makes each stored cell hold the
/// model's value (or nothing).
#[derive(Default)]
struct CellDiff {
    asserts: Vec<String>,
    retracts: Vec<String>,
}

impl CellDiff {
    /// Make cell `key` (`old` as stored, if it is) hold `new`, or retract it
    /// whole for `None`. `mid` and `coord_json` are only read to assert.
    fn cell(
        &mut self,
        mid: MeasureId,
        coord_json: &str,
        key: &str,
        old: Option<StoredCell>,
        new: Option<&Value>,
    ) -> Result<()> {
        let Some(val) = new else {
            if let Some(old) = old {
                let e = old.e;
                self.retracts.push(format!(
                    "[:db/retract {e} :cell/key {}]",
                    convert::edn_str_pub(key)
                ));
                self.retracts
                    .push(format!("[:db/retract {e} :cell/measure {}]", old.measure));
                self.retracts.push(format!(
                    "[:db/retract {e} :cell/coord {}]",
                    convert::edn_str_pub(&old.coord)
                ));
                for (a, ov) in &old.values {
                    self.retracts
                        .push(format!("[:db/retract {e} :cell/{a} {ov}]"));
                }
            }
            return Ok(());
        };
        let (attr, v) = convert::cell_value_edn(val)?;
        if let Some(old) = old {
            let mut unchanged = false;
            for (a, ov) in &old.values {
                if *a == attr {
                    // Cardinality-one: asserting the new value replaces it.
                    unchanged = *ov == v;
                } else {
                    self.retracts
                        .push(format!("[:db/retract {} :cell/{a} {ov}]", old.e));
                }
            }
            if unchanged {
                return Ok(());
            }
        }
        self.asserts
            .push(convert::cell_edn(mid, coord_json, key, attr, &v));
        Ok(())
    }

    fn transact(self, ip: &mut InProgress<'_, '_>) -> Result<()> {
        // One datom per retraction.
        transact_group(ip, 1, self.retracts)?;
        // :cell/key + :cell/measure + :cell/coord + one typed value attribute.
        transact_group(ip, 4, self.asserts)
    }
}

/// The stored cell `key`, if any: an index seek on the unique `:cell/key`.
fn stored_cell(q: &impl mentat::Queryable, key: &str) -> Result<Option<StoredCell>> {
    let k = convert::edn_str_pub(key);
    let rows = rel_on(
        q,
        &format!(
            "[:find ?e ?m ?coord :where [?e :cell/key {k}] \
             [?e :cell/measure ?m] [?e :cell/coord ?coord]]"
        ),
    )?;
    let Some(row) = rows.first() else {
        return Ok(None);
    };
    let e = convert::as_entid(&row[0])?;
    let mut cell = StoredCell {
        e,
        measure: convert::as_entid(&row[1])?,
        coord: convert::as_string(&row[2])?,
        values: Vec::new(),
    };
    for attr in [VALUE_NUMBER, VALUE_BOOLEAN, VALUE_TEXT] {
        for row in rel_on(q, &format!("[:find ?v :where [{e} :cell/{attr} ?v]]"))? {
            cell.values
                .push((attr, convert::stored_value_edn(&row[0])?));
        }
    }
    Ok(Some(cell))
}

/// Every stored cell, by `:cell/key`. Four queries, whatever the cell count.
fn stored_cells(q: &impl mentat::Queryable) -> Result<HashMap<String, StoredCell>> {
    let mut out = HashMap::new();
    let rows = rel_on(
        q,
        "[:find ?e ?key ?m ?coord :where \
         [?e :cell/key ?key] [?e :cell/measure ?m] [?e :cell/coord ?coord]]",
    )?;
    for row in rows {
        out.insert(
            convert::as_string(&row[1])?,
            StoredCell {
                e: convert::as_entid(&row[0])?,
                measure: convert::as_entid(&row[2])?,
                coord: convert::as_string(&row[3])?,
                values: Vec::new(),
            },
        );
    }
    for attr in [VALUE_NUMBER, VALUE_BOOLEAN, VALUE_TEXT] {
        let q_attr = format!("[:find ?key ?v :where [?e :cell/key ?key] [?e :cell/{attr} ?v]]");
        for row in rel_on(q, &q_attr)? {
            if let Some(c) = out.get_mut(&convert::as_string(&row[0])?) {
                c.values.push((attr, convert::stored_value_edn(&row[1])?));
            }
        }
    }
    Ok(out)
}

fn rel_on(q: &impl mentat::Queryable, query: &str) -> Result<Vec<Vec<TypedValue>>> {
    let out = q.q_once(query, None)?;
    let rel = out
        .results
        .into_rel()
        .map_err(|e| StoreError::Mentat(e.to_string()))?;
    Ok(rel
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|b| b.into_scalar().expect("scalar binding"))
                .collect()
        })
        .collect())
}

// Silence unused-import warnings for HashMap in case the module trims; it's used
// transitively by Model. (Kept explicit for readability of the load path.)
#[allow(unused_imports)]
use HashMap as _HashMap;

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use improv_core_model::{BinaryOp, DimensionSpec, Expr, ItemId};

    fn sample_model() -> Model {
        let mut m = Model::new();
        let (time, product) = (CategoryId(1), CategoryId(2));
        m.add_category(time, "Time");
        m.add_category(product, "Product");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(20), product, "Widget A");

        m.add_measure(Measure {
            id: MeasureId(100),
            name: Name("Price".into()),
            value_type: ValueType::Number,
            categories: vec![product],
            kind: MeasureKind::Input,
            description: Some("Unit price".into()),
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(102),
            name: Name("Revenue".into()),
            value_type: ValueType::Number,
            categories: vec![time, product],
            kind: MeasureKind::Derived(Formula::new(Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(Expr::Ref(MeasureId(100), DimensionSpec::default())),
                Box::new(Expr::Ref(MeasureId(101), DimensionSpec::default())),
            ))),
            description: None,
            format: None,
        });
        m.set_input(
            MeasureId(100),
            Coordinate::from_pairs([(product, ItemId(20))]),
            Value::Number(10.0),
        );
        m.add_view(improv_core_model::View {
            id: improv_core_model::ViewId(1),
            name: Name("Prices by product".into()),
            measure: MeasureId(100),
            axis_order: vec![CategoryId(2)],
            n_rows: 1,
            n_cols: 1,
            page_items: vec![],
            filters: vec![improv_core_model::Filter {
                category: CategoryId(2),
                items: vec![ItemId(20)],
            }],
            rect: Default::default(),
            placements: vec![],
        });

        // A named LAMBDA rides in the same blob.
        m.lambdas.insert(
            3,
            improv_core_model::NamedLambda {
                name: "Half".into(),
                params: vec!["x".into()],
                body: Expr::BinaryOp(
                    BinaryOp::Div,
                    Box::new(Expr::Ref(
                        improv_core_model::functions::lambda_param(0),
                        Default::default(),
                    )),
                    Box::new(Expr::Literal(Value::Number(2.0))),
                ),
            },
        );
        // Meta blob: an external function def, an external-call measure that
        // uses it, and a what-if scenario -- so `save_model`'s :meta/* step
        // (the last, easiest-to-miss step of the multi-step save) is non-empty
        // and covered by the round-trip.
        m.external_fns.insert(
            "double".into(),
            improv_core_model::ExternalFn {
                name: "double".into(),
                language: improv_core_model::Language::Pure,
                body: "return args[0] * 2".into(),
                arg_types: vec![ValueType::Number],
                return_type: ValueType::Number,
                pure: true,
            },
        );
        m.external_calls.insert(
            MeasureId(102),
            improv_core_model::ExternalCall {
                func: "double".into(),
                arg_measures: vec![MeasureId(100)],
                refresh_policy: improv_core_model::RefreshPolicy::Manual,
            },
        );
        m.add_scenario(improv_core_model::Scenario {
            id: improv_core_model::ScenarioId(1),
            name: Name("High price".into()),
            overrides: [(
                (
                    MeasureId(100),
                    Coordinate::from_pairs([(product, ItemId(20))]),
                ),
                Value::Number(99.0),
            )]
            .into_iter()
            .collect(),
        });
        m
    }

    /// `Q = Price + Price + …`, `terms` long, over Product.
    fn chain_model(terms: usize) -> Model {
        let mut m = sample_model();
        let price = || Expr::Ref(MeasureId(100), DimensionSpec::default());
        let mut e = price();
        for _ in 1..terms {
            e = Expr::BinaryOp(BinaryOp::Add, Box::new(e), Box::new(price()));
        }
        m.add_measure(Measure {
            id: MeasureId(103),
            name: Name("Q".into()),
            value_type: ValueType::Number,
            categories: vec![CategoryId(2)],
            kind: MeasureKind::Derived(Formula::new(e)),
            description: None,
            format: None,
        });
        m
    }

    #[test]
    fn a_formula_too_deep_to_read_back_loads_as_ref_errors() {
        // What a store written before the formula limits can hold: a chain
        // past the load bound (256). The model opens; Q alone is #REF!, and
        // says why. (The C3 repro, 71 terms, now reads back.)
        let mut store = ModelStore::open("").expect("open in-memory");
        store.save_model(&chain_model(300)).expect("save");
        for loaded in [
            store.load_model().expect("load"),
            store.load_partial(&[MeasureId(103)]).expect("partial"),
        ] {
            let q = &loaded.measures[&MeasureId(103)];
            let d = q.description.as_deref().unwrap();
            assert!(
                d.contains("nests too deeply to load (measure 103 Q)"),
                "{d}"
            );
            let out = improv_engine::dataflow::evaluate(&loaded, &[MeasureId(103)]).unwrap();
            let cells = &out[&MeasureId(103)];
            assert_eq!(cells.len(), 1, "one cell per Product item");
            assert!(
                cells.values().all(|v| v.to_string() == "#REF!"),
                "{cells:?}"
            );
            // The rest of the model is as saved.
            assert_eq!(
                loaded.measures[&MeasureId(102)],
                sample_model().measures[&MeasureId(102)]
            );
        }
        // Redefining Q (here: dropping it) and saving clears it.
        let mut m = store.load_model().unwrap();
        m.measures.remove(&MeasureId(103));
        store.save_model(&m).unwrap();
        assert!(!store
            .load_model()
            .unwrap()
            .measures
            .contains_key(&MeasureId(103)));
    }

    /// On 1 MiB, a Windows main thread (what `improv` runs on), the smallest
    /// thread that saves and loads a model; the engine runs on its own.
    #[test]
    fn the_deepest_allowed_formula_saves_reloads_and_evaluates_on_a_small_stack() {
        let r = std::thread::Builder::new()
            .stack_size(1 << 20)
            .spawn(|| {
                let m = chain_model(improv_core_model::MAX_FORMULA_DEPTH);
                let MeasureKind::Derived(f) = &m.measures[&MeasureId(103)].kind else {
                    unreachable!()
                };
                assert_eq!(
                    f.expr.depth_and_nodes().0,
                    improv_core_model::MAX_FORMULA_DEPTH
                );
                let mut store = ModelStore::open("").expect("open in-memory");
                store.save_model(&m).expect("save");
                let loaded = store.load_model().expect("load");
                assert_eq!(
                    loaded.measures[&MeasureId(103)],
                    m.measures[&MeasureId(103)]
                );
                // The whole model as one JSON document (`improv export`) too.
                let json = improv_core_model::json::to_string_pretty(&loaded).unwrap();
                assert_eq!(
                    improv_core_model::json::from_str::<Model>(&json).unwrap(),
                    loaded
                );
                // One level more is past the load bound: it loads as #REF!.
                let mut store = ModelStore::open("").expect("open in-memory");
                store
                    .save_model(&chain_model(improv_core_model::MAX_FORMULA_DEPTH + 1))
                    .expect("save");
                let over = store.load_model().expect("load");
                assert!(over.measures[&MeasureId(103)]
                    .description
                    .as_deref()
                    .is_some_and(|d| d.contains("nests too deeply to load")));
                let out = improv_engine::dataflow::evaluate(&loaded, &[MeasureId(103)]).unwrap();
                let (engine, snap) =
                    improv_engine::session::Engine::new(&loaded, &[MeasureId(103)]).unwrap();
                drop(engine);
                (
                    out[&MeasureId(103)]
                        .values()
                        .map(|v| v.to_string())
                        .collect::<Vec<_>>(),
                    snap.len(),
                )
            })
            .unwrap()
            .join()
            .unwrap();
        // Price is 10 at Widget A: 256 of them.
        assert_eq!(r, (vec!["2560".to_string()], 1));
    }

    #[test]
    fn save_then_load_round_trips() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let original = sample_model();
        store.save_model(&original).expect("save");
        let loaded = store.load_model().expect("load");

        assert_eq!(loaded.categories.len(), 2);
        assert_eq!(loaded.items.len(), 2);
        assert_eq!(loaded.measures.len(), 2);
        assert_eq!(loaded.inputs.len(), 1);

        // Derived measure formula survived the JSON-in-datom round trip.
        let rev = loaded.measure_by_name("Revenue").expect("revenue");
        assert!(rev.is_derived());
        assert_eq!(rev.categories.len(), 2);

        // Input cell value survived.
        let coord = Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        assert_eq!(
            loaded.input(MeasureId(100), &coord),
            Some(&Value::Number(10.0))
        );

        // The saved view (layout + filter) survived the round trip.
        let v = loaded.view_by_name("Prices by product").expect("view");
        assert_eq!(v.measure, MeasureId(100));
        assert_eq!(v.axis_order, vec![CategoryId(2)]);
        assert!(v.allows(CategoryId(2), ItemId(20)));
        assert!(!v.allows(CategoryId(2), ItemId(21)));

        // The :meta/* blob (external fns/calls + scenarios) survived too --
        // this is the LAST step of `save_model` and the one most exposed by
        // the old multi-transact-call bug this fix closes (see the atomicity
        // test below).
        assert_eq!(loaded.external_fns.len(), 1);
        assert_eq!(loaded.lambdas, original.lambdas);
        assert_eq!(
            loaded.external_fns["double"],
            original.external_fns["double"]
        );
        assert_eq!(loaded.external_calls.len(), 1);
        assert_eq!(
            loaded.external_calls[&MeasureId(102)],
            original.external_calls[&MeasureId(102)]
        );
        assert_eq!(loaded.scenarios.len(), 1);
        let scenario = loaded.scenario_by_name("High price").expect("scenario");
        assert_eq!(
            scenario.overrides.get(&(MeasureId(100), coord.clone())),
            Some(&Value::Number(99.0))
        );

        // Every field of every entity, the order of the items and of each
        // measure's categories included.
        assert_eq!(loaded, original);
    }

    /// PREV, LAST and NPV walk a category's items in the order it lists
    /// them, so a load must return that order. Past a few dozen items the
    /// query's row order is not it.
    #[test]
    fn two_hundred_items_load_in_order() {
        let path = temp_store_path("item-order");
        let mut m = sample_model();
        for i in 0..200 {
            m.add_item(ItemId(1000 + i), CategoryId(1), format!("day {i}"));
        }
        ModelStore::open(&path)
            .and_then(|mut s| s.save_model(&m))
            .expect("save");
        let mut store = ModelStore::open(&path).expect("reopen");
        assert_eq!(store.load_model().expect("load"), m);
        let partial = store.load_partial(&[MeasureId(100)]).expect("partial");
        assert_eq!(partial, m, "a partial load too");
        let _ = std::fs::remove_file(&path);
    }

    /// A three-category model whose measure lists its categories out of id
    /// order, `[3, 1, 2]`.
    fn unordered_categories_model() -> Model {
        let mut m = Model::new();
        for (id, name) in [(1, "Year"), (2, "Region"), (3, "Product")] {
            m.add_category(CategoryId(id), name);
        }
        m.add_measure(Measure {
            id: MeasureId(400),
            name: Name("Sales".into()),
            value_type: ValueType::Number,
            categories: vec![CategoryId(3), CategoryId(1), CategoryId(2)],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m
    }

    /// `:measure/categories` is a set; the order positional data (SQL/CSV
    /// columns, coordinates) is mapped by must survive save/load and
    /// load_partial anyway.
    #[test]
    fn measure_category_order_round_trips() {
        let want = vec![CategoryId(3), CategoryId(1), CategoryId(2)];
        let mut store = ModelStore::open("").expect("open in-memory");
        store
            .save_model(&unordered_categories_model())
            .expect("save");
        let loaded = store.load_model().expect("load");
        assert_eq!(loaded.measures[&MeasureId(400)].categories, want);
        let partial = store.load_partial(&[MeasureId(400)]).expect("partial");
        assert_eq!(partial.measures[&MeasureId(400)].categories, want);

        // A re-save with a new order replaces the old one.
        let mut m = loaded;
        m.measures
            .get_mut(&MeasureId(400))
            .unwrap()
            .categories
            .reverse();
        store.save_model(&m).expect("re-save");
        assert_eq!(
            store.load_model().expect("re-load").measures[&MeasureId(400)].categories,
            vec![CategoryId(2), CategoryId(1), CategoryId(3)]
        );
    }

    /// A store written before `:measure/category-order` existed (old schema,
    /// measure without the attribute) still opens -- installing the new
    /// schema over it is idempotent -- and loads its categories in id order.
    #[test]
    fn store_without_category_order_still_loads() {
        let dir = std::env::temp_dir().join(format!("improv-catorder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let path = path.to_str().unwrap();

        let start = schema::SCHEMA_EDN
            .find(" ;; The order of :measure/categories")
            .expect("category-order block");
        let tail = ":db.cardinality/one}";
        let end = start + schema::SCHEMA_EDN[start..].find(tail).unwrap() + tail.len();
        let old_schema = format!(
            "{}{}",
            &schema::SCHEMA_EDN[..start],
            &schema::SCHEMA_EDN[end..]
        );
        assert!(!old_schema.contains("category-order"));
        {
            let mut old = Store::open(path).expect("open old");
            old.transact(&old_schema).expect("old schema");
            old.transact(
                r#"[{:category/id 1 :category/name "Year"}
                    {:category/id 2 :category/name "Region"}
                    {:category/id 3 :category/name "Product"}]"#,
            )
            .expect("old categories");
            old.transact(
                r#"[{:measure/id 400 :measure/name "Sales"
                     :measure/value-type "number" :measure/kind "input"
                     :measure/categories [(lookup-ref :category/id 3)
                                          (lookup-ref :category/id 1)
                                          (lookup-ref :category/id 2)]}]"#,
            )
            .expect("old measure");
        }

        // Opening twice installs the schema twice: both must succeed.
        drop(ModelStore::open(path).expect("open old store with new schema"));
        let mut store = ModelStore::open(path).expect("re-open");
        let loaded = store.load_model().expect("load old store");
        assert_eq!(
            loaded.measures[&MeasureId(400)].categories,
            vec![CategoryId(1), CategoryId(2), CategoryId(3)]
        );
        // Re-saving writes the order, after which it is preserved.
        let mut m = loaded;
        m.measures.get_mut(&MeasureId(400)).unwrap().categories =
            vec![CategoryId(3), CategoryId(1), CategoryId(2)];
        store.save_model(&m).expect("upgrade save");
        assert_eq!(
            store.load_model().expect("load").measures[&MeasureId(400)].categories,
            vec![CategoryId(3), CategoryId(1), CategoryId(2)]
        );
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// H1-22: a measure's number format round-trips through save_model, the
    /// incremental save_changes and load_partial; going back to General
    /// retracts it. A store written before `:measure/format` existed opens
    /// (the schema is installed over it) and its measures are General.
    #[test]
    fn measure_format_round_trips_and_old_stores_load() {
        use improv_core_model::NumberFormat;
        let dir = std::env::temp_dir().join(format!("improv-format-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let path = path.to_str().unwrap();

        let start = schema::SCHEMA_EDN
            .find(" ;; How the measure's numbers are shown")
            .expect("format block");
        let tail = ":db.cardinality/one}";
        let end = start + schema::SCHEMA_EDN[start..].find(tail).unwrap() + tail.len();
        let old_schema = format!(
            "{}{}",
            &schema::SCHEMA_EDN[..start],
            &schema::SCHEMA_EDN[end..]
        );
        assert!(!old_schema.contains(":measure/format"));
        {
            let mut old = Store::open(path).expect("open old");
            old.transact(&old_schema).expect("old schema");
            old.transact(
                r#"[{:measure/id 100 :measure/name "Price"
                     :measure/value-type "number" :measure/kind "input"}]"#,
            )
            .expect("old measure");
        }
        let mut store = ModelStore::open(path).expect("open old store with new schema");
        let mut m = store.load_model().expect("load old store");
        assert_eq!(m.measures[&MeasureId(100)].format, None);

        let two = NumberFormat {
            decimals: Some(2),
            grouping: true,
        };
        let price = MeasureId(100);
        let set = |m: &mut Model, f| m.measures.get_mut(&price).unwrap().format = f;
        set(&mut m, Some(two));
        store.save_model(&m).expect("save a format");
        assert_eq!(
            store.load_model().unwrap().measures[&price].format,
            Some(two)
        );
        assert_eq!(
            store.load_partial(&[price]).unwrap().measures[&price].format,
            Some(two)
        );

        // The incremental save writes it with the structure.
        let zero = NumberFormat {
            decimals: Some(0),
            grouping: false,
        };
        set(&mut m, Some(zero));
        store.save_changes(&m, &[], true).expect("save_changes");
        assert_eq!(
            store.load_model().unwrap().measures[&price].format,
            Some(zero)
        );

        // Back to General: the attribute is retracted, not left behind.
        set(&mut m, None);
        store.save_changes(&m, &[], true).expect("clear");
        let back = store.load_model().unwrap();
        assert_eq!(back.measures[&price].format, None);
        let stored = store
            .rel("[:find ?f :where [?e :measure/format ?f]]")
            .unwrap();
        assert!(stored.is_empty(), "{stored:?}");

        // A format written by a later release: unknown fields are ignored,
        // and one this release cannot read at all shows as General.
        let mut ip = store.store.begin_transaction().unwrap();
        ip.transact(r#"[{:measure/id 100 :measure/format "{\"decimals\":1,\"percent\":true}"}]"#)
            .unwrap();
        ip.commit().unwrap();
        let one = NumberFormat {
            decimals: Some(1),
            grouping: false,
        };
        assert_eq!(
            store.load_model().unwrap().measures[&price].format,
            Some(one)
        );
        let mut ip = store.store.begin_transaction().unwrap();
        ip.transact(r#"[{:measure/id 100 :measure/format "percent"}]"#)
            .unwrap();
        ip.commit().unwrap();
        assert_eq!(store.load_model().unwrap().measures[&price].format, None);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An older release opening a newer file (as 0.11 opens a 0.12 file with
    /// number formats): an attribute this release does not know, on a
    /// measure, is ignored on load and kept by a save, which writes only the
    /// attributes it knows and retracts none it does not.
    #[test]
    fn a_later_releases_attribute_is_ignored_and_kept() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = sample_model();
        store.save_model(&m).expect("save");
        store
            .store
            .transact(
                r#"[{:db/ident :measure/later :db/valueType :db.type/string
                     :db/cardinality :db.cardinality/one}]"#,
            )
            .expect("a later schema");
        store
            .store
            .transact(r#"[{:measure/id 100 :measure/later "kept"}]"#)
            .expect("a later attribute");
        let loaded = store.load_model().expect("load");
        assert_eq!(loaded, m, "ignored");
        m.measures.get_mut(&MeasureId(100)).unwrap().name = Name("Cost".into());
        store.save_changes(&m, &[], true).expect("structure save");
        store.save_model(&m).expect("full save");
        let later = store
            .rel("[:find ?v :where [?e :measure/id 100] [?e :measure/later ?v]]")
            .unwrap();
        assert_eq!(later.len(), 1, "kept: {later:?}");
    }

    /// A view saved by a PRE-CANVAS build of Improv must still load. Those
    /// blobs are on users' disks; the only thing that ever read them is
    /// `serde_json::from_str::<View>` in `load_views`, so this drives the real
    /// store path with the real legacy bytes (transacted straight as a
    /// `:view/json` datom -- constructing it via today's `View` would test the
    /// new type against itself and prove nothing about old data).
    #[test]
    fn legacy_flat_view_blob_loads_from_the_store() {
        let mut store = ModelStore::open("").expect("open in-memory");
        // Structure first, so the loaded view's measure/categories exist.
        let mut m = sample_model();
        m.views.clear();
        store.save_model(&m).expect("save");

        // Byte-for-byte the shape `View` serialized to before canvases: no
        // `placements`, no `rect`.
        let legacy = r#"{"id":9,"name":"Legacy layout","measure":100,"axis_order":[2,1],"n_rows":1,"n_cols":1,"page_items":[],"filters":[{"category":2,"items":[20]}]}"#;
        store
            .store
            .transact(&format!(
                "[{{:view/id 9 :view/json {}}}]",
                convert::edn_str_pub(legacy)
            ))
            .expect("transact legacy view blob");

        let loaded = store.load_model().expect("load");
        let v = loaded.view_by_name("Legacy layout").expect("legacy view");
        assert_eq!(v.id, improv_core_model::ViewId(9));
        assert_eq!(v.measure, MeasureId(100));
        assert_eq!(v.axis_order, vec![CategoryId(2), CategoryId(1)]);
        assert_eq!((v.n_rows, v.n_cols), (1, 1));
        assert!(v.page_items.is_empty());
        // Behaves identically: filters still filter.
        assert!(v.allows(CategoryId(2), ItemId(20)));
        assert!(!v.allows(CategoryId(2), ItemId(21)));
        // ...as a one-matrix canvas with defaulted geometry.
        assert!(v.placements.is_empty());
        let ms = v.matrices();
        assert_eq!(ms.len(), 1);
        assert_eq!(ms[0].measure, MeasureId(100));
        assert_eq!(ms[0].filters, v.filters);
        assert_eq!(ms[0].rect, improv_core_model::CanvasRect::default());

        // Re-saving the loaded model rewrites it in the NEW shape, and that
        // still loads to the same thing (migration is idempotent, not lossy).
        store.save_model(&loaded).expect("re-save");
        let again = store.load_model().expect("re-load");
        assert_eq!(again.views, loaded.views);
    }

    /// A multi-matrix canvas view survives a real store round trip, geometry
    /// included.
    ///
    /// Also confirms the change does NOT interact with `save_model`'s two datom
    /// limits: a view is `:view/id` + `:view/json` = 2 datoms no matter how many
    /// placements the JSON holds (placements make the *string* longer, never the
    /// datom count), and placements are not `:measure/categories`, so the
    /// 5460-categories-per-measure guard is untouched. The 24 placements here
    /// would blow a per-datom budget if either were false.
    #[test]
    fn multi_placement_view_round_trips_through_the_store() {
        use improv_core_model::{CanvasRect, MatrixPlacement, View, ViewId};

        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = sample_model();
        m.views.clear();

        let mut primary = MatrixPlacement::new(MeasureId(100));
        primary.axis_order = vec![CategoryId(2)];
        primary.rect = CanvasRect {
            x: 12.5,
            y: 24.0,
            w: 400.0,
            h: 180.0,
        };
        primary.filters = vec![improv_core_model::Filter {
            category: CategoryId(2),
            items: vec![ItemId(20)],
        }];

        let mut second = MatrixPlacement::new(MeasureId(102));
        second.axis_order = vec![CategoryId(1), CategoryId(2)];
        second.n_rows = 2;
        second.n_cols = 0;
        second.page_items = vec![(CategoryId(1), ItemId(10))];
        second.rect = CanvasRect {
            x: 440.0,
            y: 24.0,
            w: 320.25,
            h: 240.0,
        };

        let extras: Vec<MatrixPlacement> = std::iter::once(second.clone())
            .chain((0u8..23).map(|i| {
                let mut p = MatrixPlacement::new(MeasureId(100));
                p.rect = CanvasRect {
                    x: f32::from(i) * 10.0,
                    y: 600.0,
                    w: 100.0,
                    h: 80.0,
                };
                p
            }))
            .collect();
        let view = View::from_matrices(
            ViewId(5),
            Name("Canvas".into()),
            primary.clone(),
            extras.clone(),
        );
        m.add_view(view.clone());

        store.save_model(&m).expect("save multi-placement view");
        let loaded = store.load_model().expect("load");
        let v = loaded.view_by_name("Canvas").expect("canvas view");

        assert_eq!(v, &view, "whole view survived the store round trip");
        assert_eq!(v.matrices().len(), 1 + extras.len());
        // Geometry, to the float.
        assert_eq!(v.rect, primary.rect);
        assert_eq!(v.placements[0].rect, second.rect);
        assert_eq!(v.placements[0].rect.w, 320.25);
        // Per-matrix pivot and filters.
        assert_eq!((v.placements[0].n_rows, v.placements[0].n_cols), (2, 0));
        assert_eq!(v.placements[0].page_items, second.page_items);
        assert!(v.allows(CategoryId(2), ItemId(20)));
        assert!(!v.allows(CategoryId(2), ItemId(21)));
        assert!(
            v.placements[0].allows(CategoryId(2), ItemId(21)),
            "matrix 2 is unfiltered -- filters are per matrix"
        );
    }

    /// Prove `save_model`'s atomicity: a save that fails partway through must
    /// not leave a mixed old/new state.
    ///
    /// Before this fix, `save_model` issued one `Store::transact` call per
    /// step (categories, items, measures, cells, views, meta): six separate
    /// SQLite transactions, each committing independently (confirmed by
    /// reading `Store::transact` in `../mentat/src/store.rs`, which opens and
    /// commits its own `InProgress` per call -- see also
    /// `AGENT_DATABASE_CONNECTIVITY.md` "Crash safety"). A crash or error
    /// between two of those steps left the earlier steps durably committed
    /// and the later ones missing or stale: a real "atomic saves" gap per
    /// IMPROV.txt.
    ///
    /// After the fix, all six steps run through ONE `InProgress` (one open
    /// SQLite transaction, via `Store::begin_transaction`) and a single
    /// trailing `ip.commit()`. If any step's `?` returns early, the
    /// `InProgress` (and its inner `rusqlite::Transaction`) is dropped
    /// without being committed; `rusqlite::Transaction`'s `Drop` rolls the
    /// whole SQLite transaction back (default `DropBehavior::Rollback`), so
    /// nothing from a failed save -- not even its earlier steps -- reaches
    /// disk/the in-memory DB.
    ///
    /// To manufacture a real, publicly-reachable transact failure we set an
    /// input cell to `Value::Number(f64::NAN)`: Rust's `f64` `Display` prints
    /// `NaN` as the bare (unquoted) EDN token `NaN`, which Mentat's
    /// `:db.type/double` typechecking rejects with `BadValuePair` (verified
    /// directly against `../mentat`: `store.transact("[{:cell/value-number
    /// NaN}]")` fails). This is a real, reachable failure -- e.g. a formula
    /// producing `0.0/0.0` fed back in as an input -- not a contrived path.
    #[test]
    fn save_partway_failure_does_not_leave_a_partial_write() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let m1 = sample_model();
        store.save_model(&m1).expect("save m1");

        // M2: a modification of M1 that touches every step BEFORE the failing
        // `cells` step (a new category+item, a renamed measure) plus the
        // failing cell itself, and would ALSO touch steps after `cells` (a
        // new view, a new scenario) were the transact ever to get that far.
        // If atomicity holds, NONE of these changes appear after the failed
        // save -- not even the ones from steps that would have run first.
        let mut m2 = m1.clone();
        let extra_cat = CategoryId(3);
        m2.add_category(extra_cat, "Region");
        m2.add_item(ItemId(30), extra_cat, "EMEA");
        m2.measures.get_mut(&MeasureId(100)).unwrap().name = Name("Price (changed)".into());
        m2.set_input(
            MeasureId(100),
            Coordinate::from_pairs([(CategoryId(2), ItemId(20))]),
            Value::Number(f64::NAN),
        );
        m2.add_view(improv_core_model::View {
            id: improv_core_model::ViewId(2),
            name: Name("Should never persist".into()),
            measure: MeasureId(100),
            axis_order: vec![],
            n_rows: 1,
            n_cols: 1,
            page_items: vec![],
            filters: vec![],
            rect: Default::default(),
            placements: vec![],
        });
        m2.add_scenario(improv_core_model::Scenario {
            id: improv_core_model::ScenarioId(2),
            name: Name("Should also never persist".into()),
            overrides: HashMap::new(),
        });

        let err = store
            .save_model(&m2)
            .expect_err("NaN cell must fail to transact");
        assert!(
            matches!(err, StoreError::Mentat(_)),
            "expected a Mentat transact error, got {err:?}"
        );

        // The store must be exactly M1 -- none of M2's changes, including the
        // ones from steps that ran before the failing `cells` step, survived.
        let after = store.load_model().expect("load after failed save");
        assert_eq!(after, m1);
    }

    /// Sort the order-insensitive `Vec` fields (`measure.categories`,
    /// `category.items`) so two models differing only in that ordering
    /// compare equal.
    fn temp_store_path(tag: &str) -> String {
        let p = std::env::temp_dir().join(format!("improv-lock-{tag}-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p.to_str().expect("utf-8 temp path").to_owned()
    }

    /// Two handles on one file stand in for two processes. B's save lands
    /// after A's load, so A's save must refuse rather than retract B's cell.
    #[test]
    fn stale_save_is_refused_and_keeps_the_other_writers_cell() {
        let path = temp_store_path("stale");
        ModelStore::open(&path)
            .and_then(|mut s| s.save_model(&sample_model()))
            .expect("seed");
        let mut a = ModelStore::open(&path).expect("open a");
        let mut b = ModelStore::open(&path).expect("open b");
        let model_a = a.load_model().expect("a loads");
        let mut model_b = b.load_model().expect("b loads");
        let b_coord = Coordinate::from_pairs([(CategoryId(2), ItemId(21))]);
        model_b.add_item(ItemId(21), CategoryId(2), "Widget B");
        model_b.set_input(MeasureId(100), b_coord.clone(), Value::Number(7.0));
        b.save_model(&model_b).expect("b saves");

        let err = a.save_model(&model_a).expect_err("a's save is stale");
        assert!(matches!(err, StoreError::Conflict(_)), "got {err:?}");

        let after = ModelStore::open(&path)
            .and_then(|mut s| s.load_model())
            .expect("reopen");
        assert_eq!(
            after.input(MeasureId(100), &b_coord),
            Some(&Value::Number(7.0))
        );
        let _ = std::fs::remove_file(&path);
    }

    /// A long-lived handle that reloads after another process wrote, then
    /// saves new cells: each write gets its own transaction (the high water
    /// moves on), and neither writer's new cell is lost. Mentat before 1.20
    /// cached the next ids, so A reused B's transaction id and B's new
    /// entity's id, and B's cell was overwritten by A's.
    #[test]
    fn a_reloaded_handle_writes_after_another_process_without_reusing_ids() {
        let path = temp_store_path("ids");
        ModelStore::open(&path)
            .and_then(|mut s| s.save_model(&sample_model()))
            .expect("seed");
        let mut a = ModelStore::open(&path).expect("open a");
        a.load_model().expect("a loads");
        // B, another process: a new item and its Price, so new entities.
        let mut b = ModelStore::open(&path).expect("open b");
        let mut model_b = b.load_model().expect("b loads");
        let at_b = Coordinate::from_pairs([(CategoryId(2), ItemId(21))]);
        model_b.add_item(ItemId(21), CategoryId(2), "Widget B");
        model_b.set_input(MeasureId(100), at_b.clone(), Value::Number(5.0));
        b.save_model(&model_b).expect("b saves");
        let after_b = b.loaded_tx().expect("b's tx");
        // A sees B's write (a reload through its own handle), then adds an
        // item and a Price of its own.
        assert_eq!(a.tx_high_water().unwrap(), after_b);
        let mut model_a = a.load_model().expect("a reloads");
        let at_a = Coordinate::from_pairs([(CategoryId(2), ItemId(22))]);
        model_a.add_item(ItemId(22), CategoryId(2), "Widget C");
        model_a.set_input(MeasureId(100), at_a.clone(), Value::Number(9.0));
        a.save_model(&model_a).expect("a saves");
        assert!(
            a.loaded_tx().unwrap() > after_b,
            "a's write is a transaction of its own"
        );
        let both = ModelStore::open(&path)
            .and_then(|mut s| s.load_model())
            .expect("reopen");
        assert_eq!(
            both.input(MeasureId(100), &at_b),
            Some(&Value::Number(5.0)),
            "b's cell"
        );
        assert_eq!(
            both.input(MeasureId(100), &at_a),
            Some(&Value::Number(9.0)),
            "a's cell"
        );
        assert_eq!(both.items[&ItemId(21)].name.0, "Widget B");
        assert_eq!(both.items[&ItemId(22)].name.0, "Widget C");
        let _ = std::fs::remove_file(&path);
    }

    /// A handle's own commit advances its base, so it can keep saving; and a
    /// handle that merely opened the store (a no-op schema transact) does not
    /// count as a writer.
    #[test]
    fn own_saves_and_bare_opens_do_not_conflict() {
        let path = temp_store_path("own");
        ModelStore::open(&path)
            .and_then(|mut s| s.save_model(&sample_model()))
            .expect("seed");
        let mut a = ModelStore::open(&path).expect("open a");
        let mut m = a.load_model().expect("load");
        a.save_model(&m).expect("first save");
        let _reader = ModelStore::open(&path).expect("another process opens");
        m.set_input(
            MeasureId(100),
            Coordinate::from_pairs([(CategoryId(2), ItemId(20))]),
            Value::Number(11.0),
        );
        a.save_model(&m).expect("second save");
        let _ = std::fs::remove_file(&path);
    }

    /// Access policies round-trip, apart from the model: a model save,
    /// full or incremental, leaves them as they are, setting them does not
    /// conflict this handle's next save, and clearing them retracts the
    /// text and keeps counting versions. A store written before they
    /// existed opens and has none.
    #[test]
    fn policies_round_trip_apart_from_the_model() {
        let path = temp_store_path("policies");
        let start = schema::SCHEMA_EDN
            .find(" ;; ACCESS POLICIES")
            .expect("policy block");
        let old_schema = format!("{}]", &schema::SCHEMA_EDN[..start]);
        assert!(!old_schema.contains(":policy/"));
        {
            let mut old = Store::open(&path).expect("open old");
            old.transact(&old_schema).expect("old schema");
        }
        let mut s = ModelStore::open(&path).expect("open old store with new schema");
        assert_eq!(s.load_policies().unwrap(), None);
        assert_eq!(s.policy_version().unwrap(), 0);
        let mut m = sample_model();
        s.save_model(&m).expect("save");

        let text = "permit (principal, action, resource);\n// \"quoted\" \\ back\tslash\n";
        let groups = r#"{"g": {"users": ["a\"b"]}}"#;
        assert_eq!(s.save_policies(Some((text, groups))).unwrap(), 1);
        let want = StoredPolicies {
            version: 1,
            text: text.into(),
            groups: groups.into(),
        };
        assert_eq!(s.load_policies().unwrap(), Some(want.clone()));

        // This handle loaded before; its save is not refused by its own set.
        m.measures.get_mut(&MeasureId(100)).unwrap().name = Name("Cost".into());
        s.save_changes(&m, &[], true).expect("structure save");
        s.save_model(&m).expect("full save");
        let mut other = ModelStore::open(&path).unwrap();
        assert_eq!(
            other.load_policies().unwrap(),
            Some(want),
            "kept by model saves"
        );
        assert_eq!(other.load_model().unwrap(), m, "the model ignores them");

        assert_eq!(other.save_policies(Some(("x", "{}"))).unwrap(), 2);
        assert_eq!(other.save_policies(None).unwrap(), 3);
        assert_eq!(other.load_policies().unwrap(), None);
        assert_eq!(other.policy_version().unwrap(), 3);
        let left = other
            .rel("[:find ?v :where [?e :policy/singleton 1] [?e :policy/text ?v]]")
            .unwrap();
        assert!(left.is_empty(), "{left:?}");
        assert_eq!(
            other.save_policies(None).unwrap(),
            4,
            "clearing none still counts"
        );
        assert_eq!(other.save_policies(Some((text, ""))).unwrap(), 5);
        assert_eq!(other.load_policies().unwrap().unwrap().groups, "");
        let _ = std::fs::remove_file(&path);
    }

    /// What an older release does with a store that has policies: its
    /// schema lacks the `:policy/*` attributes, so its load ignores them,
    /// and its saves (full and incremental) write only what it knows, so
    /// the policies survive. Simulated here by loading and saving through
    /// a model that has no policy fields, which is all an older release is;
    /// the cross-release check against the v0.12.2 binary is recorded in
    /// the commit that added the attributes.
    #[test]
    fn an_older_release_keeps_the_policies() {
        let path = temp_store_path("policies-old");
        let mut s = ModelStore::open(&path).unwrap();
        let mut m = sample_model();
        s.save_model(&m).unwrap();
        s.save_policies(Some(("permit (principal, action, resource);", "{}")))
            .unwrap();
        let mut old = ModelStore::open(&path).unwrap();
        let mut loaded = old.load_model().unwrap();
        assert_eq!(loaded, m);
        loaded.measures.get_mut(&MeasureId(100)).unwrap().name = Name("Cost".into());
        old.save_changes(&loaded, &[], true).unwrap();
        old.save_model(&loaded).unwrap();
        m = old.load_model().unwrap();
        assert_eq!(m.measures[&MeasureId(100)].name.0, "Cost");
        let kept = ModelStore::open(&path).unwrap().load_policies().unwrap();
        assert_eq!(kept.map(|p| p.version), Some(1));
        let _ = std::fs::remove_file(&path);
    }

    /// Opening a store that has the schema transacts nothing; one that lacks
    /// an attribute gets it.
    #[test]
    fn open_installs_the_schema_only_when_missing() {
        let path = temp_store_path("schema-once");
        let txs = |p: &str| -> i64 {
            Store::open(p)
                .unwrap()
                .sqlite_ref()
                .query_row("SELECT count(*) FROM timelined_transactions", [], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        drop(ModelStore::open(&path).expect("create"));
        let n = txs(&path);
        drop(ModelStore::open(&path).expect("reopen"));
        assert_eq!(txs(&path), n, "a reopen transacted");
        assert!(schema_installed(&Store::open(&path).unwrap()));
        assert!(!schema_installed(&Store::open("").unwrap()));
        let _ = std::fs::remove_file(&path);
    }

    /// Looking whether a file is a model leaves someone else's database as it
    /// was, in either journal mode, with no log left beside it.
    #[test]
    fn is_model_tells_a_store_from_another_file() {
        let model = temp_store_path("is-model");
        drop(ModelStore::open(&model).expect("create"));
        assert!(is_model(&model).unwrap());
        for mode in ["delete", "wal"] {
            let other = temp_store_path(&format!("is-model-{mode}"));
            let memory = Store::open("").unwrap();
            let sql = format!(
                "ATTACH '{other}' AS f; PRAGMA f.journal_mode = {mode}; CREATE TABLE f.mine (x)"
            );
            memory.sqlite_ref().execute_batch(&sql).unwrap();
            drop(memory);
            let before = std::fs::read(&other).unwrap();
            assert!(!is_model(&other).unwrap());
            assert!(std::fs::read(&other).unwrap() == before, "{mode}: changed");
            assert!(!std::path::Path::new(&format!("{other}-wal")).exists());
            let _ = std::fs::remove_file(&other);
        }
        std::fs::write(&model, "not a database, but long enough to be read as one").unwrap();
        assert!(!is_model(&model).unwrap());
        let _ = std::fs::remove_file(&model);
    }

    #[test]
    fn fresh_store_saves_without_a_prior_load() {
        let path = temp_store_path("fresh");
        let mut s = ModelStore::open(&path).expect("open");
        assert_eq!(s.loaded_tx(), None);
        s.save_model(&sample_model()).expect("unconditional save");
        assert_eq!(s.loaded_tx(), Some(s.tx_high_water().expect("high water")));
        let _ = std::fs::remove_file(&path);
    }

    /// Two categories of 4 items, a number measure over both and a text one
    /// over the first: the cells random edits pick from.
    fn edit_model() -> Model {
        let mut m = Model::new();
        let (a, b) = (CategoryId(1), CategoryId(2));
        m.add_category(a, "A");
        m.add_category(b, "B");
        for i in 0..4 {
            m.add_item(ItemId(10 + i), a, format!("a{i}"));
            m.add_item(ItemId(20 + i), b, format!("b{i}"));
        }
        for (id, name, vt, cats) in [
            (100, "N", ValueType::Number, vec![a, b]),
            (101, "T", ValueType::Text, vec![a]),
        ] {
            m.add_measure(Measure {
                id: MeasureId(id),
                name: Name(name.into()),
                value_type: vt,
                categories: cats,
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
        }
        m
    }

    /// A small deterministic PRNG (xorshift), so the test needs no crate.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// One random cell edit on `m`: set (a number, a text, a boolean, so a
    /// cell changes attribute too) or clear. Returns the cell.
    fn random_edit(m: &mut Model, rng: &mut Rng) -> (MeasureId, Coordinate) {
        let (a, b) = (CategoryId(1), CategoryId(2));
        let i = ItemId(10 + rng.below(4) as u32);
        let text = m.measures.contains_key(&MeasureId(101));
        let (mid, at) = if text && rng.below(3) == 0 {
            (MeasureId(101), Coordinate::from_pairs([(a, i)]))
        } else {
            let j = ItemId(20 + rng.below(4) as u32);
            (MeasureId(100), Coordinate::from_pairs([(a, i), (b, j)]))
        };
        match rng.below(5) {
            0 => {
                m.inputs.remove(&(mid, at.clone()));
            }
            1 => m.set_input(mid, at.clone(), Value::Text(format!("t{}", rng.below(3)))),
            2 => m.set_input(mid, at.clone(), Value::Boolean(rng.below(2) == 0)),
            _ => m.set_input(mid, at.clone(), Value::Number(rng.below(4) as f64)),
        }
        (mid, at)
    }

    /// One random structural edit: a new item, a renamed category, a new
    /// view, the number measure's description, format, SQL source or second
    /// category set or cleared, or the text measure dropped (with its cells,
    /// which the change set does not name) or added back.
    fn random_structure_edit(m: &mut Model, rng: &mut Rng, round: u32) {
        let n = m.measures.get_mut(&MeasureId(100)).unwrap();
        match rng.below(8) {
            4 => {
                n.description = match n.description.take() {
                    None => Some(format!("d{round}")),
                    Some(_) => None,
                }
            }
            5 => {
                n.format = match n.format {
                    None => Some(improv_core_model::NumberFormat {
                        decimals: Some(2),
                        grouping: true,
                    }),
                    Some(_) => None,
                }
            }
            6 => {
                if m.sql_sources.remove(&MeasureId(100)).is_none() {
                    let source = improv_core_model::SqlSource {
                        query: format!("SELECT {round}"),
                        dimension_columns: vec![],
                        value_column: "v".into(),
                        refresh_policy: Default::default(),
                    };
                    m.sql_sources.insert(MeasureId(100), source);
                }
            }
            7 => {
                let (a, b) = (CategoryId(1), CategoryId(2));
                n.categories = if n.categories.len() == 2 {
                    vec![b]
                } else {
                    vec![b, a]
                };
            }
            0 => m.add_item(ItemId(1000 + round), CategoryId(2), format!("n{round}")),
            1 => m.categories.get_mut(&CategoryId(1)).unwrap().name = Name(format!("A{round}")),
            2 => m.add_view(
                serde_json::from_value(serde_json::json!({
                    "id": round, "name": format!("v{round}"), "measure": 100
                }))
                .expect("a view"),
            ),
            _ if m.measures.contains_key(&MeasureId(101)) => {
                m.measures.remove(&MeasureId(101));
                m.inputs.retain(|k, _| k.0 != MeasureId(101));
            }
            _ => m.add_measure(edit_model().measures[&MeasureId(101)].clone()),
        }
    }

    /// Random edits saved through `save_cells` leave the store exactly as
    /// `save_model` of the same edits does: both reload to the model.
    #[test]
    fn save_cells_matches_save_model_after_random_edits() {
        for seed in 1..=8u64 {
            let (pa, pb) = (
                temp_store_path(&format!("cells-a{seed}")),
                temp_store_path(&format!("cells-b{seed}")),
            );
            let mut m = edit_model();
            let mut a = ModelStore::open(&pa).expect("open a");
            let mut b = ModelStore::open(&pb).expect("open b");
            a.save_model(&m).expect("seed a");
            b.save_model(&m).expect("seed b");
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            for round in 0..30 {
                let structure = round % 4 == 3;
                if structure {
                    random_structure_edit(&mut m, &mut rng, round);
                }
                let changed: Vec<_> = (0..1 + rng.below(4))
                    .map(|_| random_edit(&mut m, &mut rng))
                    .collect();
                if structure {
                    a.save_changes(&m, &changed, true).expect("save_changes");
                } else {
                    a.save_cells(&m, &changed).expect("save_cells");
                }
                b.save_model(&m).expect("save_model");
                if round % 10 == 9 {
                    let la = ModelStore::open(&pa).unwrap().load_model().unwrap();
                    let lb = ModelStore::open(&pb).unwrap().load_model().unwrap();
                    assert_eq!(la, lb, "seed {seed} round {round}");
                    assert_eq!(la, m);
                    assert_eq!(cell_datom_counts(&a), cell_datom_counts(&b));
                }
            }
            let _ = std::fs::remove_file(&pa);
            let _ = std::fs::remove_file(&pb);
        }
    }

    /// A change set past the seek limit takes the full save, same result.
    #[test]
    fn a_bulk_change_set_saves_in_full() {
        let path = temp_store_path("cells-bulk");
        let mut m = edit_model();
        let mut s = ModelStore::open(&path).expect("open");
        s.save_model(&m).expect("seed");
        let at = Coordinate::from_pairs([(CategoryId(1), ItemId(10)), (CategoryId(2), ItemId(20))]);
        m.set_input(MeasureId(100), at.clone(), Value::Number(3.0));
        let many = vec![(MeasureId(100), at); SEEK_SAVE_LIMIT + 1];
        s.save_changes(&m, &many, false).expect("bulk");
        let back = ModelStore::open(&path).unwrap().load_model().unwrap();
        assert_eq!(back, m);
        let _ = std::fs::remove_file(&path);
    }

    /// Every save writes one number to N's cells and its text to T's, so a
    /// load that reads the two on either side of a save shows it.
    #[test]
    fn a_load_never_mixes_two_saves() {
        let path = temp_store_path("torn");
        let fill = |m: &mut Model, v: u32| {
            for i in 0..4 {
                let a = (CategoryId(1), ItemId(10 + i));
                let at = Coordinate::from_pairs([a, (CategoryId(2), ItemId(20))]);
                m.set_input(MeasureId(100), at, Value::Number(f64::from(v)));
                let at = Coordinate::from_pairs([a]);
                m.set_input(MeasureId(101), at, Value::Text(v.to_string()));
            }
        };
        let mut m = edit_model();
        fill(&mut m, 0);
        let mut writer = ModelStore::open(&path).expect("open");
        writer.save_model(&m).expect("seed");
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                let mut v = 0;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    v += 1;
                    fill(&mut m, v);
                    writer.save_model(&m).expect("save");
                }
            });
            let mut reader = ModelStore::open(&path).expect("open");
            let mut mixed = Vec::new();
            for _ in 0..300 {
                let m = reader.load_model().expect("load");
                let mut seen: Vec<String> = (m.inputs.values())
                    .map(|v| match v {
                        Value::Number(n) => n.to_string(),
                        Value::Text(t) => t.clone(),
                        v => panic!("{v:?}"),
                    })
                    .collect();
                seen.sort();
                seen.dedup();
                if seen.len() > 1 {
                    mixed.push(seen);
                }
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(mixed.is_empty(), "{} of 300: {mixed:?}", mixed.len());
        });
        let _ = std::fs::remove_file(&path);
    }

    /// Setting policies does not hide a save another writer made since this
    /// handle loaded: its own save is still a conflict.
    #[test]
    fn setting_policies_keeps_a_stale_handle_stale() {
        let path = temp_store_path("policies-stale");
        let mut a = ModelStore::open(&path).expect("a");
        a.save_model(&edit_model()).expect("seed");
        let stale = a.load_model().expect("a loads");
        let mut b = ModelStore::open(&path).expect("b");
        let mut theirs = b.load_model().expect("b loads");
        theirs.add_item(ItemId(99), CategoryId(1), "theirs");
        b.save_model(&theirs).expect("b saves");
        a.save_policies(Some(("permit (principal, action, resource);", "")))
            .expect("policies");
        let e = a.save_model(&stale).expect_err("a is stale");
        assert!(matches!(e, StoreError::Conflict(_)), "{e:?}");
        assert_eq!(b.reload_model().expect("reload"), theirs);
        let _ = std::fs::remove_file(&path);
    }

    /// `save_cells` keeps `save_model`'s high-water check: a stale handle is
    /// refused and writes nothing; its own saves (either kind) chain.
    #[test]
    fn save_cells_refuses_a_stale_handle() {
        let path = temp_store_path("cells-stale");
        let m = edit_model();
        ModelStore::open(&path)
            .and_then(|mut s| s.save_model(&m))
            .expect("seed");
        let mut a = ModelStore::open(&path).expect("a");
        let mut b = ModelStore::open(&path).expect("b");
        let mut ma = a.load_model().expect("a loads");
        let mut mb = b.load_model().expect("b loads");
        let at = Coordinate::from_pairs([(CategoryId(1), ItemId(10)), (CategoryId(2), ItemId(20))]);
        mb.set_input(MeasureId(100), at.clone(), Value::Number(7.0));
        b.save_cells(&mb, &[(MeasureId(100), at.clone())])
            .expect("b saves");
        mb.set_input(MeasureId(100), at.clone(), Value::Number(8.0));
        b.save_model(&mb).expect("b chains a full save");
        b.save_cells(&mb, &[(MeasureId(100), at.clone())])
            .expect("and an unchanged cell");

        ma.set_input(MeasureId(100), at.clone(), Value::Number(9.0));
        let e = a
            .save_cells(&ma, &[(MeasureId(100), at.clone())])
            .expect_err("a is stale");
        assert!(matches!(e, StoreError::Conflict(_)), "{e:?}");
        let stored = ModelStore::open(&path).unwrap().load_model().unwrap();
        assert_eq!(stored.input(MeasureId(100), &at), Some(&Value::Number(8.0)));

        // A cell of a measure the store lacks fails whole, writing nothing.
        let mut fresh = ModelStore::open(&path).expect("unchecked");
        ma.add_measure(Measure {
            id: MeasureId(999),
            name: Name("New".into()),
            value_type: ValueType::Number,
            categories: vec![],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        ma.set_input(MeasureId(999), Coordinate::new(), Value::Number(1.0));
        assert!(fresh
            .save_cells(
                &ma,
                &[
                    (MeasureId(100), at.clone()),
                    (MeasureId(999), Coordinate::new())
                ]
            )
            .is_err());
        let stored = ModelStore::open(&path).unwrap().load_model().unwrap();
        assert_eq!(stored.input(MeasureId(100), &at), Some(&Value::Number(8.0)));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_partial_loads_only_the_dependency_closures_cells() {
        // Time x Product; Price (input), Quantity (input), Revenue = Price *
        // Quantity (derived) -- Revenue's closure is {Revenue, Price, Quantity}.
        // Unrelated (input) is a measure with its own cell that must NOT load.
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = Model::new();
        let (time, product) = (CategoryId(1), CategoryId(2));
        m.add_category(time, "Time");
        m.add_category(product, "Product");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(20), product, "WidgetA");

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
            kind: MeasureKind::Derived(Formula::new(Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(Expr::Ref(MeasureId(100), DimensionSpec::default())),
                Box::new(Expr::Ref(MeasureId(101), DimensionSpec::default())),
            ))),
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(200),
            name: Name("Unrelated".into()),
            value_type: ValueType::Number,
            categories: vec![],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });

        let price_coord = Coordinate::from_pairs([(product, ItemId(20))]);
        let qty_coord = Coordinate::from_pairs([(time, ItemId(10)), (product, ItemId(20))]);
        m.set_input(MeasureId(100), price_coord.clone(), Value::Number(10.0));
        m.set_input(MeasureId(101), qty_coord.clone(), Value::Number(5.0));
        m.set_input(MeasureId(200), Coordinate::new(), Value::Number(999.0));

        store.save_model(&m).expect("save");

        // load_partial(&[Revenue]) must load Price/Quantity's cells but NOT
        // Unrelated's, even though Unrelated's MEASURE metadata is still
        // present (categories/items/measures are always loaded in full --
        // only cell volume is filtered).
        let partial = store.load_partial(&[MeasureId(102)]).expect("load_partial");
        assert!(
            partial.measures.contains_key(&MeasureId(200)),
            "measure shape still loads"
        );
        assert_eq!(
            partial.input(MeasureId(100), &price_coord),
            Some(&Value::Number(10.0))
        );
        assert_eq!(
            partial.input(MeasureId(101), &qty_coord),
            Some(&Value::Number(5.0))
        );
        assert_eq!(
            partial.input(MeasureId(200), &Coordinate::new()),
            None,
            "Unrelated's cell must NOT be loaded -- it's outside Revenue's closure"
        );

        // The engine gets zero changes: evaluate() over the SAME partial model
        // (which is an ordinary Model) produces the same Revenue as a full load.
        let full = store.load_model().expect("load_model");
        let out_full =
            improv_engine::dataflow::evaluate(&full, &[MeasureId(102)]).expect("eval full");
        let out_partial =
            improv_engine::dataflow::evaluate(&partial, &[MeasureId(102)]).expect("eval partial");
        assert_eq!(out_full, out_partial);

        // Saving a partial model keeps the cells it never loaded, and still
        // diffs the closure's: an edit lands, a removed closure cell goes.
        let mut partial = store
            .load_partial(&[MeasureId(102)])
            .expect("reload partial");
        partial.set_input(MeasureId(100), price_coord.clone(), Value::Number(11.0));
        partial.inputs.remove(&(MeasureId(101), qty_coord.clone()));
        store.save_model(&partial).expect("save partial");
        let after = store.load_model().expect("load after");
        assert_eq!(
            after.input(MeasureId(200), &Coordinate::new()),
            Some(&Value::Number(999.0)),
            "a cell outside the closure survives a partial save"
        );
        assert_eq!(
            after.input(MeasureId(100), &price_coord),
            Some(&Value::Number(11.0))
        );
        assert_eq!(after.input(MeasureId(101), &qty_coord), None);
        // A full load lifts the scope again: dropping Unrelated now retracts it.
        let mut full = after;
        full.inputs.remove(&(MeasureId(200), Coordinate::new()));
        store.save_model(&full).expect("save full");
        let last = store.load_model().expect("load last");
        assert_eq!(last.input(MeasureId(200), &Coordinate::new()), None);
    }

    /// `load_partial`'s cell *enumeration* must be bounded by the closure, not
    /// by the size of the store: a measure outside the closure with hundreds of
    /// cells must not produce a single returned row.
    ///
    /// Checked via `ModelStore::cell_rows_returned` (test-only), which records
    /// how many rows the `load_cells` query RETURNED — before this fix the
    /// query was always the unconstrained "every (measure, coord) pair" one and
    /// non-closure measures were dropped by a `continue` in the Rust loop, so
    /// this counter would have read 402 (all cells) instead of 2, and both
    /// assertions below would fail.
    #[test]
    fn load_partial_enumeration_is_bounded_by_the_closure() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = Model::new();
        let cat = CategoryId(1);
        m.add_category(cat, "Thing");
        const BIG: u32 = 400;
        for i in 0..BIG {
            m.add_item(ItemId(1000 + i), cat, format!("item{i}"));
        }

        // Closure: Derived = Small * Small (so {Derived, Small}), 1 input cell.
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("Small".into()),
            value_type: ValueType::Number,
            categories: vec![cat],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(2),
            name: Name("Derived".into()),
            value_type: ValueType::Number,
            categories: vec![cat],
            kind: MeasureKind::Derived(Formula::new(Expr::BinaryOp(
                BinaryOp::Mul,
                Box::new(Expr::Ref(MeasureId(1), DimensionSpec::default())),
                Box::new(Expr::Ref(MeasureId(1), DimensionSpec::default())),
            ))),
            description: None,
            format: None,
        });
        // Outside the closure, and much bigger than it.
        m.add_measure(Measure {
            id: MeasureId(3),
            name: Name("Huge".into()),
            value_type: ValueType::Number,
            categories: vec![cat],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });

        let small_coord = Coordinate::from_pairs([(cat, ItemId(1000))]);
        m.set_input(MeasureId(1), small_coord.clone(), Value::Number(3.0));
        m.set_input(MeasureId(2), small_coord.clone(), Value::Number(9.0));
        for i in 0..BIG {
            m.set_input(
                MeasureId(3),
                Coordinate::from_pairs([(cat, ItemId(1000 + i))]),
                Value::Number(f64::from(i)),
            );
        }
        store.save_model(&m).expect("save");

        let partial = store.load_partial(&[MeasureId(2)]).expect("load_partial");
        // The closure has 2 cells (Small's and Derived's own stored cell); the
        // store holds 2 + BIG. The query must have returned only the former.
        assert_eq!(
            store.cell_rows_returned,
            2,
            "load_partial must not enumerate out-of-closure rows (store holds {} cells)",
            2 + BIG
        );
        assert_eq!(partial.inputs.len(), 2);
        assert_eq!(
            partial.input(MeasureId(1), &small_coord),
            Some(&Value::Number(3.0))
        );

        // Empty closure: no cells, no query (a bare `ground []` is a Mentat
        // parse error, so this branch must short-circuit, not build a query).
        let none = store.load_partial(&[]).expect("load_partial(&[])");
        assert!(none.inputs.is_empty());
        assert_eq!(store.cell_rows_returned, 0);

        // load_model still loads EVERYTHING -- no accidental filtering.
        let full = store.load_model().expect("load_model");
        assert_eq!(store.cell_rows_returned as u32, 2 + BIG);
        assert_eq!(full.inputs.len() as u32, 2 + BIG);
        assert_eq!(
            full.input(
                MeasureId(3),
                &Coordinate::from_pairs([(cat, ItemId(1000 + BIG - 1))])
            ),
            Some(&Value::Number(f64::from(BIG - 1)))
        );
    }

    #[test]
    fn load_partial_with_no_dependencies_loads_only_its_own_cells() {
        // A root with no formula/arg_measures (an ordinary input measure) has a
        // closure of just itself.
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = Model::new();
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("A".into()),
            value_type: ValueType::Number,
            categories: vec![],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(2),
            name: Name("B".into()),
            value_type: ValueType::Number,
            categories: vec![],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.set_input(MeasureId(1), Coordinate::new(), Value::Number(1.0));
        m.set_input(MeasureId(2), Coordinate::new(), Value::Number(2.0));
        store.save_model(&m).expect("save");

        let partial = store.load_partial(&[MeasureId(1)]).expect("load_partial");
        assert_eq!(
            partial.input(MeasureId(1), &Coordinate::new()),
            Some(&Value::Number(1.0))
        );
        assert_eq!(partial.input(MeasureId(2), &Coordinate::new()), None);
    }

    const WIDE_CAT: CategoryId = CategoryId(1);

    /// A model with `n_cells` input cells over `n_cells` items of one category,
    /// so BOTH the items group and the cells group exceed a single safe
    /// transact.
    fn wide_model(n_cells: u32) -> Model {
        let mut m = Model::new();
        m.add_category(WIDE_CAT, "Thing");
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("Amount".into()),
            value_type: ValueType::Number,
            categories: vec![WIDE_CAT],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        for i in 0..n_cells {
            m.add_item(ItemId(1000 + i), WIDE_CAT, format!("item{i}"));
            m.set_input(
                MeasureId(1),
                Coordinate::from_pairs([(WIDE_CAT, ItemId(1000 + i))]),
                Value::Number(f64::from(i) * 1.5),
            );
        }
        m
    }

    fn assert_wide_round_trip(n_cells: u32) {
        let mut store = ModelStore::open("").expect("open in-memory");
        store.save_model(&wide_model(n_cells)).expect("save large");

        let loaded = store.load_model().expect("load large");
        assert_eq!(loaded.items.len() as u32, n_cells);
        assert_eq!(loaded.inputs.len() as u32, n_cells);
        // Spot-check the first, a middle, and the last cell's value.
        for i in [0, n_cells / 2, n_cells - 1] {
            assert_eq!(
                loaded.input(
                    MeasureId(1),
                    &Coordinate::from_pairs([(WIDE_CAT, ItemId(1000 + i))])
                ),
                Some(&Value::Number(f64::from(i) * 1.5)),
                "cell {i} of {n_cells}"
            );
        }
    }

    /// A model past Mentat's hard transact ceiling must save and round-trip.
    ///
    /// Mentat's `insert_non_fts_searches` `assert!`s that a single transact
    /// carries fewer than `32766 / 6` = 5461 datoms, and *aborts the process*
    /// otherwise (`Too many values: 6 * 5461 >= 32766`). Before the chunking
    /// fix `save_model` put every entity of a kind in ONE transact, so this
    /// test panicked rather than failed: 6000 cells (and 6000 items) are each
    /// well past that limit.
    #[test]
    fn save_and_load_model_past_mentats_transact_limit() {
        assert_wide_round_trip(6_000);
    }

    /// Same, but far enough past the boundary to prove *many* chunks work and
    /// not just the first one.
    #[test]
    fn save_and_load_model_spanning_many_chunks() {
        assert_wide_round_trip(12_000);
    }

    /// Chunking must not weaken atomicity: a failure in a *later* chunk of the
    /// cells group rolls back the earlier chunks of that same group, not just
    /// the earlier groups.
    #[test]
    fn a_failure_in_a_later_chunk_rolls_back_earlier_chunks() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = wide_model(6_000);
        // NaN prints as the bare EDN token `NaN`, which Mentat's
        // `:db.type/double` typecheck rejects -- same mechanism as
        // `save_partway_failure_does_not_leave_a_partial_write`. Which chunk it
        // lands in depends on HashMap iteration order, which is the point:
        // whichever chunk fails, everything before it must vanish.
        m.set_input(
            MeasureId(1),
            Coordinate::from_pairs([(WIDE_CAT, ItemId(1000))]),
            Value::Number(f64::NAN),
        );
        let err = store.save_model(&m).expect_err("NaN cell must fail");
        assert!(matches!(err, StoreError::Mentat(_)), "got {err:?}");

        // Nothing from the failed save survived: not the categories/items
        // transacted before the cells group, and not the cell chunks that
        // succeeded before the failing one.
        let after = store.load_model().expect("load after failed save");
        assert!(
            after.inputs.is_empty(),
            "{} cells leaked",
            after.inputs.len()
        );
        assert!(after.items.is_empty(), "{} items leaked", after.items.len());
        assert!(after.categories.is_empty());
    }

    /// A measure carrying `n` categories, numbered from `first_id`.
    fn measure_with_n_categories_from(n: usize, first_id: u32) -> Model {
        let mut m = Model::new();
        let mut cats = Vec::with_capacity(n);
        for i in 0..n {
            let c = CategoryId(first_id + i as u32);
            m.add_category(c, format!("cat{i}"));
            cats.push(c);
        }
        m.add_measure(Measure {
            id: MeasureId(7),
            name: Name("Very Wide".into()),
            value_type: ValueType::Number,
            categories: cats,
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m
    }

    fn measure_with_n_categories(n: usize) -> Model {
        measure_with_n_categories_from(n, 1)
    }

    /// One entity wider than the store's per-transact ceiling must come back as
    /// an error, not kill the process.
    ///
    /// Chunking (`MAX_DATOMS_PER_TRANSACT`) fixed groups of entities, but a
    /// measure is indivisible: `:measure/categories` is cardinality-many, so
    /// 5461+ categories on one measure put 5461+ datoms in a single
    /// `insert_non_fts_searches` call, which `assert!`s and *aborts*. Against
    /// the pre-guard code this exact input printed
    /// `Too many values: 6 * 5461 >= 32766` from `../mentat/db/src/db.rs:949`.
    #[test]
    fn measure_past_the_single_entity_ceiling_errors_instead_of_aborting() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let m = measure_with_n_categories(MAX_CATEGORIES_PER_MEASURE + 1);
        let err = store
            .save_model(&m)
            .expect_err("over-wide measure must fail");

        let msg = err.to_string();
        assert!(matches!(err, StoreError::Integrity(_)), "got {err:?}");
        // The diagnostic names the offending entity and the real limit.
        assert!(msg.contains("measure 7"), "{msg}");
        assert!(msg.contains("Very Wide"), "{msg}");
        assert!(msg.contains("5461"), "{msg}");
        assert!(
            msg.contains(&MAX_CATEGORIES_PER_MEASURE.to_string()),
            "{msg}"
        );

        // The refused save left nothing behind (the `InProgress` is dropped
        // before `commit`), so a later smaller save is unaffected.
        assert!(store.load_model().expect("load").measures.is_empty());
    }

    /// The last savable width still saves and round-trips — the guard must not
    /// be off by one. 5460 is measured, not assumed: 5461 aborts (see above).
    #[test]
    fn measure_at_the_single_entity_ceiling_round_trips() {
        assert_eq!(MAX_CATEGORIES_PER_MEASURE, 5460);
        let mut store = ModelStore::open("").expect("open in-memory");
        let m = measure_with_n_categories(MAX_CATEGORIES_PER_MEASURE);
        store.save_model(&m).expect("5460 categories must save");

        let loaded = store.load_model().expect("load");
        assert_eq!(
            loaded.measures[&MeasureId(7)].categories.len(),
            MAX_CATEGORIES_PER_MEASURE
        );
    }

    /// A measure that left a category, as 0.15.0 saved it twice: the
    /// category came back and counts as the measure's own. Its cells say
    /// otherwise, and only when they all agree.
    #[test]
    fn a_measure_opens_with_the_categories_its_cells_have() {
        let (time, product) = (CategoryId(1), CategoryId(2));
        let mut m = Model::new();
        m.add_category(time, "Time");
        m.add_category(product, "Product");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(20), product, "A");
        m.add_item(ItemId(21), product, "B");
        let at = |pairs: &[(CategoryId, u32)]| {
            Coordinate::from_pairs(pairs.iter().map(|(c, i)| (*c, ItemId(*i))))
        };
        let measure = |id, name: &str| Measure {
            id: MeasureId(id),
            name: Name(name.into()),
            value_type: ValueType::Number,
            categories: vec![product, time],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        };
        for (id, name) in [(100, "Price"), (101, "Rate"), (102, "Mixed"), (103, "Full")] {
            m.add_measure(measure(id, name));
        }
        m.add_measure(measure(104, "Empty"));
        for (id, pairs) in [
            (100, [(product, 20)].as_slice()),
            (100, &[(product, 21)]),
            (101, &[]),
            (102, &[(product, 20)]),
            (102, &[(time, 10)]),
            (103, &[(time, 10), (product, 20)]),
        ] {
            m.set_input(MeasureId(id), at(pairs), Value::Number(7.0));
        }
        let mut store = ModelStore::open("").expect("open in-memory");
        store.save_model(&m).expect("save");
        let back = store.load_model().expect("load");
        let cats = |id| back.measures[&MeasureId(id)].categories.clone();
        assert_eq!(cats(100), [product]);
        assert_eq!(cats(101), []);
        for id in [102, 103, 104] {
            assert_eq!(cats(id), [product, time], "{id}");
        }
        assert_eq!(back.inputs, m.inputs);
        store.save_model(&back).expect("save");
        assert_eq!(store.load_model().expect("load"), back);
    }

    /// Moving a measure to other categories leaves none of the old ones, on
    /// disk or in the next load. A file an older release wrote holds the
    /// union, which can be wider than one transact takes: it loads as it was
    /// last saved, and a save narrows it or drops the measure without
    /// tripping Mentat's `assert!`.
    #[test]
    fn categories_a_measure_left_do_not_pile_up() {
        let refs = |s: &ModelStore| {
            let q = "[:find ?c :where [?e :measure/id 7] [?e :measure/categories ?c]]";
            s.rel(q).expect("refs").len()
        };
        let mut store = ModelStore::open("").expect("open in-memory");
        store
            .save_model(&measure_with_n_categories_from(3_000, 1))
            .expect("first save");
        // The first set of categories stays in the model; only the measure moves.
        let mut moved = measure_with_n_categories_from(3_000, 10_000);
        for i in 0..3_000 {
            moved.add_category(CategoryId(1 + i), format!("cat{i}"));
        }
        store.save_model(&moved).expect("moved");
        assert_eq!(refs(&store), 3_000);
        assert_eq!(store.load_model().expect("load"), moved);

        // What 0.15.0 left behind: the old refs beside the new.
        let damage = |s: &mut ModelStore| {
            let old: Vec<String> = (1..=3_000)
                .map(|c| format!("(lookup-ref :category/id {c})"))
                .collect();
            let old = old.join(" ");
            s.store
                .transact(&format!("[{{:measure/id 7 :measure/categories [{old}]}}]"))
                .expect("damage");
            assert_eq!(refs(s), 6_000);
        };
        damage(&mut store);
        assert_eq!(store.load_model().expect("load damaged"), moved);
        store.save_changes(&moved, &[], true).expect("narrow");
        assert_eq!(refs(&store), 3_000);

        damage(&mut store);
        let mut without = store.load_model().expect("load damaged");
        without.measures.clear();
        store.save_changes(&without, &[], true).expect("drop it");
        assert_eq!(store.load_model().expect("load"), without);
    }

    /// Strings containing newlines, tabs or CRs must survive save/reload.
    /// `edn_str` used to emit `\\n`/`\\t`/`\\r`, but Mentat's EDN reader drops the
    /// backslash rather than interpreting it, so `"a\\nb"` reloaded as `"anb"` --
    /// silent corruption of any description, name, or Text cell with whitespace
    /// control characters in it.
    #[test]
    fn control_characters_survive_a_round_trip() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = Model::new();
        let cat = CategoryId(1);
        m.add_category(cat, "Line\nBreak");
        m.add_item(ItemId(10), cat, "Tab\tItem");
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("Multi\nLine".into()),
            value_type: ValueType::Text,
            categories: vec![cat],
            kind: MeasureKind::Input,
            description: Some("first\nsecond\tthird\rfourth".into()),
            format: None,
        });
        m.set_input(
            MeasureId(1),
            Coordinate::from_pairs([(cat, ItemId(10))]),
            Value::Text("cell\nwith\ttabs".into()),
        );
        store.save_model(&m).expect("save");
        let back = store.load_model().expect("load");

        assert_eq!(back.categories[&cat].name.0, "Line\nBreak");
        assert_eq!(back.items[&ItemId(10)].name.0, "Tab\tItem");
        let got = &back.measures[&MeasureId(1)];
        assert_eq!(got.name.0, "Multi\nLine");
        assert_eq!(
            got.description.as_deref(),
            Some("first\nsecond\tthird\rfourth")
        );
        assert_eq!(
            back.input(MeasureId(1), &Coordinate::from_pairs([(cat, ItemId(10))])),
            Some(&Value::Text("cell\nwith\ttabs".into()))
        );
    }

    /// One measure per value type, two cells each: what `load_model` hands
    /// back must equal what was saved, type for type (P1: the per-type value
    /// queries must not mix attributes up or lose dates to text).
    fn mixed_type_model() -> Model {
        let mut m = Model::new();
        let cat = CategoryId(1);
        m.add_category(cat, "Thing");
        m.add_item(ItemId(10), cat, "a");
        m.add_item(ItemId(11), cat, "b");
        let dt = |s: &str| {
            Value::DateTime(
                chrono::DateTime::parse_from_rfc3339(s)
                    .unwrap()
                    .with_timezone(&chrono::Utc),
            )
        };
        let cols = [
            (ValueType::Number, Value::Number(1.5), Value::Number(-2.0)),
            (
                ValueType::Text,
                Value::Text("hi".into()),
                Value::Text(String::new()),
            ),
            (
                ValueType::Boolean,
                Value::Boolean(true),
                Value::Boolean(false),
            ),
            (
                ValueType::DateTime,
                dt("2026-01-02T03:04:05Z"),
                dt("1999-12-31T23:59:59.5Z"),
            ),
            (ValueType::Enum, Value::Enum(3), Value::Enum(0)),
        ];
        for (i, (vt, a, b)) in cols.into_iter().enumerate() {
            let mid = MeasureId(100 + i as u32);
            m.add_measure(Measure {
                id: mid,
                name: Name(format!("M{i}")),
                value_type: vt,
                categories: vec![cat],
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
            m.set_input(mid, Coordinate::from_pairs([(cat, ItemId(10))]), a);
            m.set_input(mid, Coordinate::from_pairs([(cat, ItemId(11))]), b);
        }
        m
    }

    #[test]
    fn load_model_returns_identical_cells_for_every_value_type() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let m = mixed_type_model();
        store.save_model(&m).expect("save");
        let loaded = store.load_model().expect("load");
        assert_eq!(loaded.inputs, m.inputs);
        let partial = store.load_partial(&[MeasureId(103)]).expect("partial");
        assert_eq!(partial.inputs.len(), 2);
        assert_eq!(
            partial.input(
                MeasureId(103),
                &Coordinate::from_pairs([(CategoryId(1), ItemId(10))])
            ),
            m.input(
                MeasureId(103),
                &Coordinate::from_pairs([(CategoryId(1), ItemId(10))])
            )
        );
    }

    /// P1 stress: a 100k-cell load must take seconds, not minutes (it was
    /// ~290 s with one query per cell). Release mode recommended:
    /// `cargo test --release -p improv_storage_mentat -- --ignored`.
    #[test]
    #[ignore = "stress: 100k cells; run with --ignored"]
    fn load_100k_cells_is_fast() {
        let mut store = ModelStore::open("").expect("open in-memory");
        store.save_model(&wide_model(100_000)).expect("save");
        let t = std::time::Instant::now();
        let loaded = store.load_model().expect("load");
        let took = t.elapsed();
        assert_eq!(loaded.inputs.len(), 100_000);
        // Target is 5 s in release; debug builds get headroom.
        let limit = if cfg!(debug_assertions) { 60 } else { 5 };
        eprintln!("100k-cell load_model: {took:?}");
        assert!(took.as_secs() < limit, "100k-cell load took {took:?}");
    }

    /// How many cell value datoms the store holds, across all three typed
    /// value attributes, and how many cell entities.
    fn cell_datom_counts(store: &ModelStore) -> (usize, usize) {
        let values = [VALUE_NUMBER, VALUE_BOOLEAN, VALUE_TEXT]
            .iter()
            .map(|a| {
                store
                    .rel(&format!("[:find ?e ?v :where [?e :cell/{a} ?v]]"))
                    .unwrap()
                    .len()
            })
            .sum();
        let entities = store
            .rel("[:find ?e :where [?e :cell/key _]]")
            .unwrap()
            .len();
        (values, entities)
    }

    /// P2: re-saving an unchanged model adds no cell datoms, a changed value
    /// replaces the old one, and a cleared cell is retracted instead of
    /// lingering on disk (and coming back on the next load).
    #[test]
    fn resave_keeps_cell_datoms_flat_and_retracts_stale_ones() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = mixed_type_model();
        let n = m.inputs.len();
        for _ in 0..3 {
            store.save_model(&m).expect("save");
            assert_eq!(cell_datom_counts(&store), (n, n));
        }

        // A changed value replaces the old one (cardinality-one).
        let a = Coordinate::from_pairs([(CategoryId(1), ItemId(10))]);
        m.set_input(MeasureId(100), a.clone(), Value::Number(42.0));
        store.save_model(&m).expect("save changed");
        assert_eq!(cell_datom_counts(&store), (n, n));
        assert_eq!(store.load_model().unwrap().inputs, m.inputs);

        // A cleared cell is gone from the store, not just from the model.
        m.inputs.remove(&(MeasureId(101), a.clone()));
        store.save_model(&m).expect("save cleared");
        assert_eq!(cell_datom_counts(&store), (n - 1, n - 1));
        assert_eq!(store.load_model().unwrap().inputs, m.inputs);

        // A cell whose measure changed type keeps one value attribute, the new
        // one: the old typed value is retracted.
        let mut loaded = store.load_model().unwrap();
        loaded.measures.get_mut(&MeasureId(100)).unwrap().value_type = ValueType::Text;
        loaded.set_input(MeasureId(100), a.clone(), Value::Text("now text".into()));
        let b = Coordinate::from_pairs([(CategoryId(1), ItemId(11))]);
        loaded.set_input(MeasureId(100), b, Value::Text("also".into()));
        store.save_model(&loaded).expect("save retyped");
        assert_eq!(cell_datom_counts(&store), (n - 1, n - 1));
        assert_eq!(store.load_model().unwrap().inputs, loaded.inputs);
    }

    /// Paths the main fixture skips: a SQL-sourced measure, a CALL blob with
    /// no function defs, a cell re-saved under another value type (the old
    /// attribute is retracted; a value whose type differs from the measure's
    /// still loads), `reload_model`, and an empty `load_partial` closure.
    #[test]
    fn sql_source_call_blob_and_retyped_cell_round_trip() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let product = CategoryId(2);
        let mut m = Model::new();
        m.add_category(product, "Product");
        m.add_item(ItemId(20), product, "Widget A");
        m.add_measure(Measure {
            id: MeasureId(100),
            name: Name("Price".into()),
            value_type: ValueType::Number,
            categories: vec![product],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.sql_sources.insert(
            MeasureId(100),
            improv_core_model::SqlSource {
                query: "SELECT p, v FROM t".into(),
                dimension_columns: vec!["p".into()],
                value_column: "v".into(),
                refresh_policy: Default::default(),
            },
        );
        m.external_calls.insert(
            MeasureId(100),
            improv_core_model::ExternalCall {
                func: "f".into(),
                arg_measures: vec![],
                refresh_policy: Default::default(),
            },
        );
        let coord = Coordinate::from_pairs([(product, ItemId(20))]);
        m.set_input(MeasureId(100), coord.clone(), Value::Number(1.0));
        store.save_model(&m).expect("save");
        m.set_input(MeasureId(100), coord.clone(), Value::Text("n/a".into()));
        store.save_model(&m).expect("re-save");

        let loaded = store.reload_model().expect("reload");
        assert_eq!(loaded.sql_sources, m.sql_sources);
        assert_eq!(loaded.external_calls, m.external_calls);
        assert_eq!(loaded.inputs, m.inputs);

        let partial = store.load_partial(&[]).expect("partial");
        assert!(partial.inputs.is_empty());
        assert_eq!(partial.measures.len(), 1);
    }

    /// A meta blob carrying only scenarios survives a round trip. A non-finite
    /// number has no EDN double spelling, so its save is a recoverable error
    /// (not an abort) that leaves the store untouched.
    #[test]
    fn scenarios_only_meta_round_trips_and_infinite_cell_is_refused() {
        let mut store = ModelStore::open("").expect("open in-memory");
        let mut m = Model::new();
        m.add_category(CategoryId(1), "Time");
        m.add_item(ItemId(10), CategoryId(1), "2025");
        m.add_measure(Measure {
            id: MeasureId(1),
            name: Name("X".into()),
            value_type: ValueType::Number,
            categories: vec![CategoryId(1)],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        let coord = Coordinate::from_pairs([(CategoryId(1), ItemId(10))]);
        m.set_input(MeasureId(1), coord.clone(), Value::Number(2.5));
        m.add_scenario(improv_core_model::Scenario {
            id: improv_core_model::ScenarioId(1),
            name: Name("Up".into()),
            overrides: [((MeasureId(1), coord.clone()), Value::Number(2.0))]
                .into_iter()
                .collect(),
        });
        store.save_model(&m).expect("save");
        let loaded = store.load_model().expect("load");
        assert_eq!(loaded.scenarios, m.scenarios);
        assert_eq!(loaded.inputs, m.inputs);

        let mut inf = m.clone();
        inf.set_input(MeasureId(1), coord, Value::Number(f64::INFINITY));
        let err = store.save_model(&inf).expect_err("inf has no EDN form");
        assert!(matches!(err, StoreError::Mentat(_)), "got {err:?}");
        assert_eq!(store.load_model().expect("reload").inputs, m.inputs);
    }

    /// What a model drops is gone after a save: a removed measure, view,
    /// item or category does not come back on the next load (only cells
    /// used to be diffed), and the kept entities are untouched.
    #[test]
    fn save_retracts_dropped_measures_views_items_and_categories() {
        use improv_core_model::{View, ViewId};
        let path = temp_store_path("dropped");
        let mut m = Model::new();
        m.add_category(CategoryId(1), "Time");
        m.add_category(CategoryId(2), "Region");
        m.add_item(ItemId(10), CategoryId(1), "Q1");
        m.add_item(ItemId(11), CategoryId(1), "Q2");
        m.add_item(ItemId(20), CategoryId(2), "North");
        for (id, name, cats) in [
            (1, "Price", vec![CategoryId(1)]),
            (2, "Cost", vec![CategoryId(1), CategoryId(2)]),
        ] {
            m.add_measure(Measure {
                id: MeasureId(id),
                name: Name(name.into()),
                value_type: ValueType::Number,
                categories: cats,
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
        }
        let at = |pairs: &[(u32, u32)]| {
            Coordinate::from_pairs(pairs.iter().map(|&(c, i)| (CategoryId(c), ItemId(i))))
        };
        m.set_input(MeasureId(1), at(&[(1, 10)]), Value::Number(4.0));
        m.set_input(MeasureId(2), at(&[(1, 10), (2, 20)]), Value::Number(9.0));
        let view = |id: u32, name: &str| -> View {
            serde_json::from_str(&format!(r#"{{"id":{id},"name":"{name}","measure":1}}"#))
                .expect("a view")
        };
        m.add_view(view(1, "a"));
        m.add_view(view(2, "b"));
        let mut s = ModelStore::open(&path).expect("open");
        s.save_model(&m).expect("save");

        // Drop Cost (and its cell), Region (and North), Q2 and view b.
        let mut smaller = s.load_model().expect("load");
        smaller.measures.remove(&MeasureId(2));
        smaller.inputs.retain(|(mid, _), _| *mid != MeasureId(2));
        smaller.categories.remove(&CategoryId(2));
        smaller.items.remove(&ItemId(20));
        smaller.items.remove(&ItemId(11));
        smaller
            .categories
            .get_mut(&CategoryId(1))
            .expect("Time")
            .items
            .retain(|i| *i != ItemId(11));
        smaller.views.remove(&ViewId(2));
        s.save_model(&smaller).expect("save the smaller model");

        let back = ModelStore::open(&path)
            .and_then(|mut s| s.load_model())
            .expect("reload");
        assert_eq!(back, smaller, "nothing dropped came back");
        // Re-adding a dropped id afterwards is a clean new entity.
        let mut again = back.clone();
        again.add_item(ItemId(11), CategoryId(1), "Q2 again");
        s.save_model(&again).expect("re-add");
        let back = ModelStore::open(&path)
            .and_then(|mut s| s.load_model())
            .expect("reload");
        assert_eq!(back.items[&ItemId(11)].name.0, "Q2 again");

        // So does an emptied meta blob: a dropped LAMBDA stays dropped.
        let mut with = back.clone();
        let l = improv_core_model::NamedLambda {
            name: Name("Twice".into()),
            params: vec!["x".into()],
            body: Expr::Literal(Value::Number(2.0)),
        };
        with.lambdas.insert(1, l);
        s.save_model(&with).expect("define");
        s.save_model(&back).expect("drop it");
        let reread = ModelStore::open(&path)
            .and_then(|mut s| s.load_model())
            .expect("reload");
        assert!(reread.lambdas.is_empty(), "the dropped LAMBDA came back");
        let _ = std::fs::remove_file(&path);
    }
}
