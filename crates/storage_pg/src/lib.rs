//! Persist an Improv `Model` in Postgres, in the `improv.*` catalog that the
//! `pg_improv` extension computes over (design:
//! `docs/reviews/2026-10-14-pg-improv-design.md` §2, §5).
//!
//! [`PgModelStore`] mirrors `improv_storage_mentat::ModelStore` method for
//! method. The model is stored normalized: one row per category, item,
//! measure and view, input cells either in their *bound* fact table (an
//! `improv.binding` row maps a measure to `SELECT dims…, value FROM rel`) or,
//! when unbound, in `improv.cell`. `improv.model_version` is the optimistic
//! concurrency token.
//!
//! Encoding (v1; the extension must read the same):
//! - `measure.formula`: written as serde JSON of the `Formula` AST (the DSL
//!   printer lives in the GUI crate); read as JSON or, failing that, as DSL
//!   text (`Target = expr`, what the extension's `improv.define` writes);
//! - `measure.value_type`: `number | boolean | text | datetime | enum`;
//! - `cell.coord`: `{"<category id>": <item id>, …}`;
//! - cell values: plain JSON scalars (number, bool, string; datetimes as
//!   RFC 3339 strings);
//! - `lambda.definition`: written as serde JSON of the `NamedLambda`; read as
//!   JSON or as `Name = LAMBDA(…)` text (what `improv.define` writes);
//! - `measure.format`: serde JSON of the `NumberFormat`, NULL for General
//!   (a value that does not read as one loads as General);
//! - `meta.blob`: `{external_fns, external_calls, scenarios, sql_sources}`.
//!   Before `improv.lambda` it also held `lambdas`, still read for a model
//!   with no `improv.lambda` row.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
#![cfg_attr(coverage_nightly, allow(unused_features))]

use improv_core_model::{
    parse_stored_definition, parse_stored_expr, CategoryId, Coordinate, Definition, ExternalCall,
    ExternalFn, Formula, ItemId, Measure, MeasureId, MeasureKind, Model, Name, Scenario,
    ScenarioId, SqlSource, Value, ValueError, ValueErrorKind, ValueType,
};
use postgres::{Client, GenericClient, IsolationLevel};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

pub mod tls;

#[cfg(test)]
mod tests;

/// The catalog this client depends on (design §2), created when the
/// `pg_improv` extension is not installed so a plain Postgres works too.
///
/// Kept in this ONE place so it can be reconciled with the extension's own
/// catalog SQL; nothing else in this crate issues DDL against `improv.*`.
pub const CATALOG_SQL: &str = r#"
CREATE SCHEMA IF NOT EXISTS improv;
CREATE TABLE IF NOT EXISTS improv.model (
    id        bigserial PRIMARY KEY,
    name      text NOT NULL UNIQUE,
    sync_mode text NOT NULL DEFAULT 'logical'
              CHECK (sync_mode IN ('logical', 'trigger', 'commit', 'manual')),
    slot_name text,
    created   timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS improv.category (
    model_id bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    id       bigint NOT NULL,
    name     text NOT NULL,
    PRIMARY KEY (model_id, id)
);
CREATE TABLE IF NOT EXISTS improv.item (
    model_id    bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    id          bigint NOT NULL,
    category_id bigint NOT NULL,
    name        text NOT NULL,
    PRIMARY KEY (model_id, id)
);
CREATE TABLE IF NOT EXISTS improv.measure (
    model_id    bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    id          bigint NOT NULL,
    name        text NOT NULL,
    value_type  text NOT NULL,
    kind        text NOT NULL CHECK (kind IN ('input', 'derived')),
    formula     text,
    description text,
    categories  bigint[] NOT NULL DEFAULT '{}',
    format      jsonb,
    PRIMARY KEY (model_id, id)
);
CREATE TABLE IF NOT EXISTS improv.binding (
    model_id   bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    measure_id bigint NOT NULL,
    rel        regclass NOT NULL,
    value_col  text NOT NULL,
    dim_cols   jsonb NOT NULL,
    PRIMARY KEY (model_id, measure_id)
);
CREATE TABLE IF NOT EXISTS improv.cell (
    model_id   bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    measure_id bigint NOT NULL,
    coord      jsonb NOT NULL,
    value      jsonb NOT NULL,
    PRIMARY KEY (model_id, measure_id, coord)
);
CREATE TABLE IF NOT EXISTS improv.view (
    model_id bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    id       bigint NOT NULL,
    name     text NOT NULL,
    layout   jsonb NOT NULL,
    PRIMARY KEY (model_id, id)
);
CREATE TABLE IF NOT EXISTS improv.meta (
    model_id bigint PRIMARY KEY REFERENCES improv.model(id) ON DELETE CASCADE,
    blob     jsonb NOT NULL
);
CREATE TABLE IF NOT EXISTS improv.model_version (
    model_id bigint PRIMARY KEY REFERENCES improv.model(id) ON DELETE CASCADE,
    tx       bigint NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS improv.lambda (
    model_id   bigint NOT NULL REFERENCES improv.model(id) ON DELETE CASCADE,
    id         bigint NOT NULL,
    name       text NOT NULL,
    definition text NOT NULL,
    PRIMARY KEY (model_id, id)
);
-- Shared with the pg_improv extension (design §9.2): the same DDL in
-- idempotent form (this runs against an existing database); the extension
-- uses plain CREATE. Both pin mint_items' search_path.
ALTER TABLE improv.binding ADD COLUMN IF NOT EXISTS agg text
  CHECK (agg IN ('sum', 'avg', 'min', 'max', 'count', 'count_distinct'));
ALTER TABLE improv.measure ADD COLUMN IF NOT EXISTS format jsonb;
CREATE UNIQUE INDEX IF NOT EXISTS item_name_uniq ON improv.item (model_id, category_id, name);
CREATE OR REPLACE FUNCTION improv.mint_items(p_model bigint, p_cats bigint[], p_names text[])
RETURNS TABLE (category_id bigint, name text, id bigint) LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  PERFORM 1 FROM improv.model m WHERE m.id = p_model FOR UPDATE;
  INSERT INTO improv.item (model_id, id, category_id, name)
  SELECT p_model,
         (SELECT coalesce(max(i.id), 0) FROM improv.item i WHERE i.model_id = p_model)
           + row_number() OVER (ORDER BY s.c, s.n),
         s.c, s.n
  FROM (SELECT DISTINCT u.c, u.n FROM unnest(p_cats, p_names) AS u(c, n)
        WHERE NOT EXISTS (SELECT 1 FROM improv.item i
                          WHERE i.model_id = p_model AND i.category_id = u.c AND i.name = u.n)) s
  ON CONFLICT DO NOTHING;
  RETURN QUERY
    SELECT i.category_id, i.name, i.id FROM improv.item i
    JOIN (SELECT DISTINCT u.c, u.n FROM unnest(p_cats, p_names) AS u(c, n)) w
      ON i.model_id = p_model AND i.category_id = w.c AND i.name = w.n;
END $$;
"#;

/// A model's stored access policies: Cedar policy text, the groups as JSON,
/// and the version (how many times they were set or cleared). The same
/// shape as `improv_storage_mentat::StoredPolicies`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPolicies {
    pub version: i64,
    pub text: String,
    pub groups: String,
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    /// Never produced by this backend; present so the variants match
    /// `improv_storage_mentat::StoreError`.
    #[error("mentat error: {0}")]
    Mentat(String),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("data integrity: {0}")]
    Integrity(String),
    /// Another writer bumped `improv.model_version` since this handle loaded.
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("postgres error: {0}")]
    Pg(String),
    /// A value the column of a bound cell does not take: a fraction in an
    /// integer column, say, or a number past its range.
    #[error("{0}")]
    Refused(String),
}

pub type Result<T> = std::result::Result<T, StoreError>;

impl From<postgres::Error> for StoreError {
    fn from(e: postgres::Error) -> Self {
        StoreError::Pg(match e.as_db_error() {
            Some(db) => db.message().to_string(),
            None => e.to_string(),
        })
    }
}

const CONFLICT_MSG: &str =
    "the model was changed by another writer since it was loaded; reload and retry";

/// Split `postgres://…?model=<name>[&…]` into the connection string without
/// the `model` parameter and the model name (required).
pub fn split_model_url(url: &str) -> Result<(String, String)> {
    let (base, query) = url.split_once('?').unwrap_or((url, ""));
    let mut model = None;
    let mut rest = Vec::new();
    for p in query.split('&').filter(|p| !p.is_empty()) {
        match p.strip_prefix("model=") {
            Some(m) => model = Some(m.to_string()),
            None => rest.push(p),
        }
    }
    let model = model.filter(|m| !m.is_empty()).ok_or_else(|| {
        StoreError::Pg(
            "a postgres model URL needs ?model=<name> (e.g. postgres://me@db/sales?model=plan)"
                .into(),
        )
    })?;
    let conn = if rest.is_empty() {
        base.to_string()
    } else {
        format!("{base}?{}", rest.join("&"))
    };
    Ok((conn, model))
}

/// A model name as a URL spells it (`My%20Plan`), decoded; as it is when
/// that is not UTF-8.
fn decoded(name: &str) -> String {
    let bytes = percent_encoding::percent_decode_str(name);
    bytes.decode_utf8().map_or(name.into(), Into::into)
}

/// The model a URL's `name` means, if there is one: the one of that very
/// name, as releases before 0.15.1 made them, else the decoded name's.
fn find_model(client: &mut Client, name: &str) -> Result<Option<i64>> {
    let catalog = "SELECT to_regclass('improv.model') IS NOT NULL";
    if !client.query_one(catalog, &[])?.get::<_, bool>(0) {
        return Ok(None);
    }
    let row = client.query_opt(
        "SELECT id FROM improv.model WHERE name IN ($1, $2) ORDER BY name <> $1 LIMIT 1",
        &[&name, &decoded(name)],
    )?;
    Ok(row.map(|r| r.get(0)))
}

/// Connect to a model URL's database. Returns the model's name with it.
fn dial(url: &str) -> Result<(Client, String)> {
    let (conn, name) = split_model_url(url)?;
    // A non-database connect error may echo the DSN; keep only its kind.
    let client = tls::connect(&conn).map_err(|e| {
        StoreError::Pg(match e {
            tls::ConnectError::Refused(m) => m,
            tls::ConnectError::Tls(m) => format!("postgres connect failed: {m}"),
            tls::ConnectError::Driver(e) => match e.as_db_error() {
                Some(db) => format!("postgres connect failed: {}", db.message()),
                None => "postgres connect failed (connection error)".into(),
            },
        })
    })?;
    Ok((client, name))
}

/// Quote an identifier the way `quote_ident` does (always quoted).
fn ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

fn id32(v: i64) -> Result<u32> {
    u32::try_from(v).map_err(|_| StoreError::Integrity(format!("id {v} is out of range")))
}

fn vt_name(vt: ValueType) -> &'static str {
    match vt {
        ValueType::Number => "number",
        ValueType::Boolean => "boolean",
        ValueType::Text => "text",
        ValueType::DateTime => "datetime",
        ValueType::Enum => "enum",
    }
}

fn vt_parse(s: &str) -> Result<ValueType> {
    Ok(match s {
        "number" => ValueType::Number,
        "boolean" => ValueType::Boolean,
        "text" => ValueType::Text,
        "datetime" => ValueType::DateTime,
        "enum" => ValueType::Enum,
        other => {
            return Err(StoreError::Integrity(format!(
                "unknown value type {other:?}"
            )))
        }
    })
}

/// A cell value as the JSON scalar stored in `improv.cell.value` and fed to
/// a bound table through `jsonb_populate_recordset`.
fn value_to_json(v: &Value) -> Result<serde_json::Value> {
    Ok(match v {
        // Whole numbers without the `.0` that no integer column takes; from
        // 1e16 on serde_json writes an exponent, which jsonb turns into
        // digits. Those of 2^63 are past a bigint's range, though both of its
        // ends read as that: the cast gives the end.
        Value::Number(n) if n.fract() == 0.0 && (n.abs() < 1e16 || n.abs() == 2f64.powi(63)) => {
            (*n as i64).into()
        }
        Value::Number(n) => serde_json::json!(n),
        Value::Boolean(b) => (*b).into(),
        Value::Text(s) => s.as_str().into(),
        Value::DateTime(d) => d.to_rfc3339().into(),
        Value::Enum(e) => (*e).into(),
        Value::Error(e) => {
            return Err(StoreError::Integrity(format!(
                "an error value cannot be stored as an input ({e:?})"
            )))
        }
    })
}

/// The value of type `vt` that `j` is, or an error when it is of another.
fn json_to_value(vt: ValueType, j: &serde_json::Value) -> Result<Value> {
    use serde_json::Value as J;
    Ok(match (vt, j) {
        (ValueType::Number, J::Number(n)) => Value::Number(n.as_f64().unwrap_or(f64::NAN)),
        // A NaN or an infinity, which JSON has no number for: a float
        // column's is its name, and a cell saved before 0.15.1 is null. One
        // such cell is an error to see and fix, not a model that won't open.
        (ValueType::Number, j)
            if j.is_null() || matches!(j.as_str(), Some("NaN" | "Infinity" | "-Infinity")) =>
        {
            Value::Error(ValueError::new(ValueErrorKind::Num))
        }
        (ValueType::Enum, J::Number(n)) if n.as_u64().is_some_and(|n| n <= u32::MAX as u64) => {
            Value::Enum(n.as_u64().unwrap_or_default() as u32)
        }
        (ValueType::Boolean, J::Bool(b)) => Value::Boolean(*b),
        (ValueType::DateTime, J::String(s)) => match chrono::DateTime::parse_from_rfc3339(s) {
            Ok(dt) => Value::DateTime(dt.with_timezone(&chrono::Utc)),
            Err(_) => Value::Text(s.clone()),
        },
        (ValueType::Text, J::String(s)) => Value::Text(s.clone()),
        (ValueType::Text, other) => Value::Text(other.to_string()),
        _ => {
            return Err(StoreError::Integrity(format!(
                "{j} is not a {} value",
                vt_name(vt)
            )))
        }
    })
}

/// The value of type `vt` in a bound column, from `to_jsonb`'s text of it. A
/// numeric past the range of a double is an error, as an infinity is.
fn bound_value(vt: ValueType, text: &str) -> Result<Value> {
    match serde_json::from_str(text) {
        Err(_) if vt == ValueType::Number => Ok(ValueError::new(ValueErrorKind::Num).into()),
        j => json_to_value(vt, &j?),
    }
}

/// What [`bound_value`] makes of the number `v`, in SQL: a float8, NaN for
/// an error, NULL for no cell. From the same text, as a cast of a `real`
/// has other digits; a cast of what no double holds fails, so not of that.
fn read_number(v: &str) -> String {
    format!(
        "CASE WHEN to_jsonb({v}) BETWEEN '-2.5e-324' AND '2.5e-324' THEN 0 \
         WHEN to_jsonb({v}) BETWEEN '-{max:e}' AND '{max:e}' THEN to_jsonb({v})::text::float8 \
         WHEN {v} IS NOT NULL THEN 'NaN' END",
        max = f64::MAX
    )
}

/// The SQL aggregate call of a binding's `agg` over `v`. Postgres has no
/// `min(bool)` or `max(bool)`: they are `bool_and` and `bool_or`.
/// `count_distinct` is `count(v)`: the caller reads it over `SELECT
/// DISTINCT dims, v` (two hash aggregates, not `count(DISTINCT v)`'s sort).
fn agg_call(agg: &str, v: &str, vt: ValueType) -> Result<String> {
    match (agg, vt) {
        ("min", ValueType::Boolean) => Ok(format!("bool_and({v})")),
        ("max", ValueType::Boolean) => Ok(format!("bool_or({v})")),
        ("sum" | "avg" | "min" | "max" | "count", _) => Ok(format!("{agg}({v})")),
        ("count_distinct", _) => Ok(format!("count({v})")),
        _ => Err(StoreError::Integrity(format!(
            "unknown binding agg {agg:?}"
        ))),
    }
}

fn value_type_of(model: &Model, m: MeasureId) -> Result<ValueType> {
    model
        .measures
        .get(&m)
        .map(|m| m.value_type)
        .ok_or_else(|| StoreError::Integrity(format!("cell for unknown measure {}", m.0)))
}

/// A formula stored as DSL text: `Target = expr` (the extension's form) or a
/// bare `expr`.
fn parse_formula_text(
    model: &Model,
    text: &str,
) -> std::result::Result<Formula, improv_core_model::ParseError> {
    // Stored text: held to the load bound, not a new formula's limit.
    match parse_stored_definition(model, text) {
        Ok(Definition::Formula(ft)) => Ok(ft.formula),
        Err(e) if e.is_limit() => Err(e),
        _ => parse_stored_expr(model, text),
    }
}

/// The non-structural parts of a model, as `improv.meta.blob`.
#[derive(serde::Deserialize, Default)]
struct Meta {
    #[serde(default)]
    external_fns: HashMap<String, ExternalFn>,
    #[serde(default)]
    external_calls: HashMap<MeasureId, ExternalCall>,
    #[serde(default)]
    scenarios: HashMap<ScenarioId, Scenario>,
    #[serde(default)]
    sql_sources: HashMap<MeasureId, SqlSource>,
    #[serde(default)]
    lambdas: std::collections::BTreeMap<u32, improv_core_model::NamedLambda>,
}

/// One `improv.binding` row, resolved against the model.
struct Binding {
    measure: MeasureId,
    /// `"schema"."table"`, quoted.
    table: String,
    value_col: String,
    /// `(category, column)`, in `dim_cols` key order.
    dims: Vec<(CategoryId, String)>,
    /// `sum | avg | min | max | count | count_distinct`: rows per coordinate are aggregated
    /// on load and the measure is read-only.
    agg: Option<String>,
}

/// The query that reads a bound measure's cells: the text of its dimension
/// columns `dims`, and the value as JSON.
fn select_bound(
    table: &str,
    dims: &[&str],
    value_col: &str,
    agg: Option<&str>,
    vt: ValueType,
) -> Result<String> {
    let mut cols: Vec<String> = dims.iter().map(|c| format!("{}::text", ident(c))).collect();
    let mut v = ident(value_col);
    let mut table = table.to_owned();
    if agg == Some("count_distinct") {
        // pg_model's `select_bound_sql` form: equal to count(DISTINCT v).
        let inner: Vec<String> = cols
            .iter()
            .enumerate()
            .map(|(i, c)| format!("{c} AS d{i}"))
            .collect();
        table = format!(
            "(SELECT DISTINCT {}, {v} AS v FROM {table}) d",
            inner.join(", ")
        );
        cols = (0..cols.len()).map(|i| format!("d{i}")).collect();
        v = "v".into();
    }
    if let Some(a) = agg {
        v = agg_call(a, &v, vt)?;
    }
    // A date/timestamp column as timestamptz: its JSON is RFC 3339.
    if vt == ValueType::DateTime {
        v = format!("({v})::timestamptz");
    }
    cols.push(format!("to_jsonb({v})::text"));
    let select = format!("SELECT {} FROM {table}", cols.join(", "));
    Ok(match agg {
        None => select,
        Some(_) => {
            let by: Vec<String> = (1..cols.len()).map(|i| i.to_string()).collect();
            format!("{select} GROUP BY {}", by.join(", "))
        }
    })
}

/// The model's bindings. One whose measure is gone does not count: a save
/// before 0.15.1 left it behind, and the model could not load past it.
fn bindings(c: &mut impl GenericClient, model: &Model, mid: i64) -> Result<Vec<Binding>> {
    let rows = c.query(
        "SELECT b.measure_id, n.nspname::text, c.relname::text, b.value_col, b.dim_cols::text, \
                b.agg \
         FROM improv.binding b JOIN pg_class c ON c.oid = b.rel \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN improv.measure m ON m.model_id = b.model_id AND m.id = b.measure_id \
         WHERE b.model_id = $1 ORDER BY b.measure_id",
        &[&mid],
    )?;
    rows.iter()
        .map(|r| {
            let cols: BTreeMap<String, String> = serde_json::from_str(r.get(4))?;
            let dims = cols
                .into_iter()
                .map(|(cat, col)| {
                    model
                        .category_by_name(&cat)
                        .map(|c| (c.id, col))
                        .ok_or_else(|| {
                            StoreError::Integrity(format!("binding names unknown category {cat:?}"))
                        })
                })
                .collect::<Result<_>>()?;
            Ok(Binding {
                measure: MeasureId(id32(r.get(0))?),
                table: format!("{}.{}", ident(r.get(1)), ident(r.get(2))),
                value_col: r.get(3),
                dims,
                agg: r.get(5),
            })
        })
        .collect()
}

fn version(c: &mut impl GenericClient, mid: i64, lock: bool) -> Result<i64> {
    let sql = if lock {
        "SELECT tx FROM improv.model_version WHERE model_id = $1 FOR UPDATE"
    } else {
        "SELECT tx FROM improv.model_version WHERE model_id = $1"
    };
    Ok(c.query_one(sql, &[&mid])?.get(0))
}

/// What a [`PgModelStore`] last loaded or saved: the base `save_model` diffs
/// against, so a save writes only what this client changed. Carry it across
/// handles with [`PgModelStore::set_snapshot`], as with `loaded_tx`.
#[derive(Debug, Clone)]
pub struct PgSnapshot {
    /// Bound input cells, as read from their fact tables.
    bound: HashMap<(MeasureId, Coordinate), Value>,
    /// Unbound input cells, as read from `improv.cell`.
    cells: HashMap<(MeasureId, Coordinate), Value>,
    /// Row ids per catalog table (`category`, `item`, `measure`, `view`,
    /// `lambda`).
    ids: HashMap<&'static str, HashSet<i64>>,
    /// The named LAMBDAs, to write only the changed ones.
    lambdas: BTreeMap<u32, improv_core_model::NamedLambda>,
    /// Item names, to address a removed bound cell whose item is gone.
    names: HashMap<ItemId, String>,
}

impl PgSnapshot {
    /// `model` as stored; `cells` is its unbound part.
    fn new(model: &Model, cells: HashMap<(MeasureId, Coordinate), Value>) -> Self {
        let bound = model
            .inputs
            .iter()
            .filter(|(k, _)| !cells.contains_key(*k))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut s = PgSnapshot {
            bound,
            cells,
            ids: HashMap::new(),
            lambdas: BTreeMap::new(),
            names: HashMap::new(),
        };
        s.set_structure(model);
        s
    }

    /// Follow a save of `keys` (and, with `structure`, of everything but
    /// the cells) in place. `bound`: the measures bound to fact tables.
    fn update(
        &mut self,
        model: &Model,
        keys: &BTreeSet<&(MeasureId, Coordinate)>,
        bound: &HashSet<MeasureId>,
        structure: bool,
    ) {
        for k in keys {
            let held = if bound.contains(&k.0) {
                &mut self.bound
            } else {
                &mut self.cells
            };
            match model.inputs.get(*k) {
                Some(v) => held.insert((*k).clone(), v.clone()),
                None => held.remove(*k),
            };
        }
        if !structure {
            return;
        }
        let kept = |k: &(MeasureId, Coordinate)| model.measures.contains_key(&k.0);
        if self.ids["measure"]
            .iter()
            .any(|m| !model.measures.contains_key(&MeasureId(*m as u32)))
        {
            self.cells.retain(|k, _| kept(k));
            self.bound.retain(|k, _| kept(k));
        }
        self.set_structure(model);
    }

    /// The row ids, LAMBDAs and item names of `model`.
    fn set_structure(&mut self, model: &Model) {
        self.ids = HashMap::from([
            (
                "category",
                model.categories.keys().map(|i| i64::from(i.0)).collect(),
            ),
            ("item", model.items.keys().map(|i| i64::from(i.0)).collect()),
            (
                "measure",
                model.measures.keys().map(|i| i64::from(i.0)).collect(),
            ),
            ("view", model.views.keys().map(|i| i64::from(i.0)).collect()),
            (
                "lambda",
                model.lambdas.keys().map(|i| i64::from(*i)).collect(),
            ),
        ]);
        self.names = model
            .items
            .values()
            .map(|i| (i.id, i.name.0.clone()))
            .collect();
        self.lambdas = model.lambdas.clone();
    }
}

/// Refuse to set cells of a measure the database does not hold (a new
/// measure needs a structural save first, or with them). Clearing one is a
/// delete: the save that drops a measure names the cells it had.
fn check_measures_saved(
    tx: &mut impl GenericClient,
    mid: i64,
    model: &Model,
    keys: &BTreeSet<&(MeasureId, Coordinate)>,
) -> Result<()> {
    let measures: Vec<i64> = keys
        .iter()
        .filter(|k| model.inputs.contains_key(*k))
        .map(|k| i64::from(k.0 .0))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let known: HashSet<i64> = tx
        .query(
            "SELECT id FROM improv.measure WHERE model_id = $1 AND id = ANY($2)",
            &[&mid, &measures],
        )?
        .iter()
        .map(|r| r.get(0))
        .collect();
    match measures.iter().find(|m| !known.contains(m)) {
        Some(m) => Err(StoreError::Integrity(format!(
            "a cell of measure {m}, which is not saved; save the model first"
        ))),
        None => Ok(()),
    }
}

/// Write the unbound cells among `keys`: upsert those the model holds
/// (unless the snapshot has the same value), delete the others.
fn write_named_cells(
    tx: &mut impl GenericClient,
    mid: i64,
    model: &Model,
    keys: &BTreeSet<&(MeasureId, Coordinate)>,
    bound: &HashSet<MeasureId>,
    base: Option<&PgSnapshot>,
) -> Result<()> {
    let (mut ms, mut coords, mut vals) = (Vec::new(), Vec::new(), Vec::new());
    let (mut gm, mut gk) = (Vec::new(), Vec::new());
    for k @ (m, coord) in keys.iter().copied().filter(|k| !bound.contains(&k.0)) {
        match model.inputs.get(k) {
            Some(v) if base.is_some_and(|s| s.cells.get(k) == Some(v)) => {}
            Some(v) => {
                ms.push(i64::from(m.0));
                coords.push(serde_json::to_string(&coord.dims)?);
                vals.push(value_to_json(v)?.to_string());
            }
            None => {
                gm.push(i64::from(m.0));
                gk.push(serde_json::to_string(&coord.dims)?);
            }
        }
    }
    if !gm.is_empty() {
        tx.execute(DELETE_CELLS_SQL, &[&mid, &gm, &gk])?;
    }
    if !ms.is_empty() {
        tx.execute(UPSERT_CELLS_SQL, &[&mid, &ms, &coords, &vals])?;
    }
    Ok(())
}

/// Delete the unbound cells of every measure the model dropped: those the
/// snapshot held, or without one every measure the model lacks.
fn delete_cells_of_dropped(
    tx: &mut impl GenericClient,
    mid: i64,
    model: &Model,
    base: Option<&PgSnapshot>,
) -> Result<()> {
    let keep: HashSet<i64> = model.measures.keys().map(|m| i64::from(m.0)).collect();
    let Some(s) = base else {
        let keep: Vec<i64> = keep.into_iter().collect();
        tx.execute(
            "DELETE FROM improv.cell WHERE model_id = $1 AND measure_id <> ALL($2)",
            &[&mid, &keep],
        )?;
        return Ok(());
    };
    let gone: Vec<i64> = s.ids["measure"]
        .iter()
        .filter(|m| !keep.contains(m))
        .copied()
        .collect();
    if !gone.is_empty() {
        tx.execute(
            "DELETE FROM improv.cell WHERE model_id = $1 AND measure_id = ANY($2)",
            &[&mid, &gone],
        )?;
    }
    Ok(())
}

/// Delete `improv.cell` rows by (measure ids, coord JSON texts).
const DELETE_CELLS_SQL: &str =
    "DELETE FROM improv.cell c USING unnest($2::int8[], $3::text[]) u(m, k) \
     WHERE c.model_id = $1 AND c.measure_id = u.m AND c.coord = u.k::jsonb";

/// Upsert `improv.cell` rows by (measure ids, coord JSON texts, value JSON
/// texts), leaving an unchanged value's row alone.
const UPSERT_CELLS_SQL: &str = "INSERT INTO improv.cell(model_id, measure_id, coord, value) \
     SELECT $1, m, k::jsonb, v::jsonb FROM unnest($2::int8[], $3::text[], $4::text[]) u(m, k, v) \
     ON CONFLICT (model_id, measure_id, coord) DO UPDATE SET value = EXCLUDED.value \
     WHERE improv.cell.value IS DISTINCT FROM EXCLUDED.value";

/// Delete the `improv.<table>` rows the model dropped: with a snapshot
/// (`loaded`), only those it held, so rows another client added since
/// survive; without one, every row the model lacks.
fn delete_dropped(
    tx: &mut impl GenericClient,
    mid: i64,
    table: &str,
    keep: &[i64],
    loaded: Option<&HashSet<i64>>,
) -> Result<()> {
    let Some(loaded) = loaded else {
        tx.execute(
            &format!("DELETE FROM improv.{table} WHERE model_id = $1 AND id <> ALL($2)"),
            &[&mid, &keep],
        )?;
        return Ok(());
    };
    let keep: HashSet<&i64> = keep.iter().collect();
    let gone: Vec<i64> = loaded
        .iter()
        .filter(|i| !keep.contains(i))
        .copied()
        .collect();
    if !gone.is_empty() {
        tx.execute(
            &format!("DELETE FROM improv.{table} WHERE model_id = $1 AND id = ANY($2)"),
            &[&mid, &gone],
        )?;
    }
    Ok(())
}

/// Delete the measures, items and categories the model dropped, and the
/// bindings of measures that are gone. Before anything is written, so an
/// item can take a dropped one's name; children before parents, should the
/// catalog grow foreign keys.
fn delete_dropped_structure(
    tx: &mut impl GenericClient,
    mid: i64,
    model: &Model,
    base: Option<&PgSnapshot>,
) -> Result<()> {
    let measures: Vec<i64> = model.measures.keys().map(|i| i64::from(i.0)).collect();
    let items: Vec<i64> = model.items.keys().map(|i| i64::from(i.0)).collect();
    let categories: Vec<i64> = model.categories.keys().map(|i| i64::from(i.0)).collect();
    for (table, keep) in [
        ("measure", &measures),
        ("item", &items),
        ("category", &categories),
    ] {
        delete_dropped(tx, mid, table, keep, base.map(|s| &s.ids[table]))?;
    }
    // A measure's binding goes with it: a new measure given its id would
    // read the old one's table.
    tx.execute(
        "DELETE FROM improv.binding b WHERE b.model_id = $1 AND NOT EXISTS \
         (SELECT 1 FROM improv.measure m WHERE m.model_id = $1 AND m.id = b.measure_id)",
        &[&mid],
    )?;
    Ok(())
}

/// Write the model's items, touching only the rows that differ: those are
/// deleted, then inserted, so two items can swap names.
///
/// With a snapshot, an id it does not hold is only ever inserted: a load
/// mints items for new values of a bound table without moving the model's
/// version, so another client may have given the id (or the name) to an
/// item since. That is a [`StoreError::Conflict`]; overwriting the row
/// would hand that item's cells, views and policies to this one.
///
/// A renamed item whose old name a table in `bound` still holds is refused:
/// the next load would read that name as another item, with all the cells.
fn write_items(
    tx: &mut impl GenericClient,
    mid: i64,
    model: &Model,
    base: Option<&PgSnapshot>,
    bound: &[Binding],
) -> Result<()> {
    const ITEMS: &str = "unnest($2::int8[], $3::int8[], $4::text[]) n(id, category_id, name)";
    let (mut ids, mut cats, mut names) = (Vec::new(), Vec::new(), Vec::new());
    for i in model.items.values() {
        ids.push(i64::from(i.id.0));
        cats.push(i64::from(i.category.0));
        names.push(i.name.0.as_str());
    }
    let ours: Option<Vec<i64>> = base.map(|s| s.ids["item"].iter().copied().collect());
    for r in tx.query(
        &format!(
            "DELETE FROM improv.item i USING {ITEMS} WHERE i.model_id = $1 AND i.id = n.id \
             AND (i.category_id, i.name) IS DISTINCT FROM (n.category_id, n.name) \
             AND ($5::int8[] IS NULL OR i.id = ANY($5)) \
             RETURNING i.id, i.category_id, i.name"
        ),
        &[&mid, &ids, &cats, &names, &ours],
    )? {
        let (id, cat) = (ItemId(id32(r.get(0))?), CategoryId(id32(r.get(1))?));
        let old: &str = r.get(2);
        if model.items[&id].category != cat {
            continue;
        }
        for b in bound {
            let Some((_, col)) = b.dims.iter().find(|(c, _)| *c == cat) else {
                continue;
            };
            let sql = format!(
                "SELECT EXISTS (SELECT 1 FROM {} t WHERE t.{}::text = $1)",
                b.table,
                ident(col)
            );
            if tx.query_one(&sql, &[&old])?.get(0) {
                return Err(StoreError::Integrity(format!(
                    "cannot rename item {old:?} to {:?}: it comes from column {col} of table {}. \
                     Change it there, then reload",
                    model.items[&id].name.0, b.table
                )));
            }
        }
    }
    tx.execute(
        &format!(
            "INSERT INTO improv.item(model_id, id, category_id, name) \
             SELECT $1, n.* FROM {ITEMS} WHERE NOT EXISTS (SELECT 1 FROM improv.item i \
             WHERE i.model_id = $1 AND (i.id, i.category_id, i.name) = (n.id, n.category_id, n.name))"
        ),
        &[&mid, &ids, &cats, &names],
    )
    .map_err(|e| {
        let taken = e.code() == Some(&postgres::error::SqlState::UNIQUE_VIOLATION);
        // Two items of one name in this model clash with no one else's.
        let distinct: HashSet<_> = cats.iter().zip(&names).collect();
        if taken && base.is_some() && distinct.len() == names.len() {
            StoreError::Conflict(CONFLICT_MSG.into())
        } else {
            e.into()
        }
    })?;
    Ok(())
}

/// Write binding `b`'s input cells to its fact table: values only, never DDL
/// or a row delete (a row may hold other measures).
///
/// With a snapshot (`base`) only the cells added, changed or removed since it
/// are written, each guarded by its loaded value: `UPDATE … SET value = <new>
/// WHERE <dims> AND value IS NOT DISTINCT FROM <loaded>` (a removed cell's
/// new value is NULL; an added cell's loaded one is NULL), and an added cell
/// no row holds is `INSERT`ed. A guard matching no row (or several) means the
/// cell changed in the database since the load: [`StoreError::Conflict`].
/// Without a snapshot every cell is written, unchecked.
/// `jsonb_populate_record` casts each JSON value to its column's type.
///
/// Numbers are compared as a load reads them ([`read_number`]): the column
/// can hold more digits than the double it was loaded as, and a row that
/// reads the same keeps them.
///
/// `only`: write just these cells (see [`PgModelStore::save_cells`]), not
/// every cell of the measure.
fn write_bound(
    tx: &mut impl GenericClient,
    model: &Model,
    b: &Binding,
    base: Option<&PgSnapshot>,
    only: Option<&BTreeSet<&(MeasureId, Coordinate)>>,
) -> Result<()> {
    // Deleting a measure must not wipe its column.
    let Some(measure) = model.measures.get(&b.measure) else {
        return Ok(());
    };
    let snap = base.map(|s| &s.bound);
    // An aggregated measure is never written; without a snapshot there is
    // no telling what changed, so nothing is checked either.
    if b.agg.is_some() && snap.is_none() {
        return Ok(());
    }
    // (coordinate, value now, value as loaded); `None`: no cell.
    let mut diff = Vec::new();
    if let Some(keys) = only {
        for k in keys.iter().filter(|k| k.0 == b.measure) {
            let (new, old) = (model.inputs.get(*k), snap.and_then(|s| s.get(*k)));
            if snap.is_none() || new != old {
                diff.push((&k.1, new, old));
            }
        }
    } else {
        for (k, v) in &model.inputs {
            if k.0 != b.measure {
                continue;
            }
            let old = snap.and_then(|s| s.get(k));
            if snap.is_none() || old != Some(v) {
                diff.push((&k.1, Some(v), old));
            }
        }
        for (k, v) in snap.into_iter().flatten() {
            if k.0 == b.measure && !model.inputs.contains_key(k) {
                diff.push((&k.1, None, Some(v)));
            }
        }
    }
    if diff.is_empty() {
        return Ok(());
    }
    if b.agg.is_some() {
        return Err(StoreError::Integrity(format!(
            "aggregated measure {} is read-only",
            measure.name.0
        )));
    }
    let json = |v: Option<&Value>| v.map_or(Ok(serde_json::Value::Null), value_to_json);
    let (mut xs, mut labels) = (Vec::new(), Vec::new());
    for (coord, new, old) in &diff {
        let mut n = serde_json::Map::new();
        let mut names = Vec::new();
        for (cat, col) in &b.dims {
            let name = coord
                .get(*cat)
                .and_then(|i| {
                    let gone = || base.and_then(|s| s.names.get(&i)).map(String::as_str);
                    model.items.get(&i).map(|i| i.name.0.as_str()).or_else(gone)
                })
                .ok_or_else(|| {
                    StoreError::Integrity(format!(
                        "a cell of measure {} lacks a {} item",
                        b.measure.0, col
                    ))
                })?;
            n.insert(col.clone(), name.into());
            names.push(name);
        }
        n.insert(b.value_col.clone(), json(*new)?);
        let mut x = serde_json::Map::from_iter([("n".to_string(), n.into())]);
        if base.is_some() {
            let old = match old {
                // A NaN, an infinity or a number past a double's range.
                Some(Value::Error(_)) => "NaN".into(),
                old => json(*old)?,
            };
            let o = serde_json::Map::from_iter([(b.value_col.clone(), old.clone())]);
            x.insert("o".into(), o.into());
            x.insert("read".into(), old);
        }
        xs.push(serde_json::Value::Object(x));
        labels.push(names.join(", "));
    }

    let (t, v) = (&b.table, ident(&b.value_col));
    let on = b
        .dims
        .iter()
        .map(|(_, c)| format!("t.{0} = n.{0}", ident(c)))
        .chain(std::iter::once("true".to_string()))
        .collect::<Vec<_>>()
        .join(" AND ");
    let src = format!(
        "jsonb_array_elements($1::text::jsonb) WITH ORDINALITY e(x, i), \
         LATERAL jsonb_populate_record(NULL::{t}, e.x->'n') n"
    );
    let number = measure.value_type == ValueType::Number;
    let read = |row: &str| match number {
        true => read_number(&format!("{row}.{v}")),
        false => format!("{row}.{v}"),
    };
    let guard = match base {
        Some(_) => {
            // As the column has it: what it made of a number saved to it,
            // which a `numeric(10,2)` rounds.
            let same = format!(
                "t.{v} IS NOT DISTINCT FROM (jsonb_populate_record(NULL::{t}, e.x->'o')).{v}"
            );
            match number {
                // Only when they do not read the same: a value rounded up
                // as it was read can be past the column's range.
                true => format!(
                    "CASE WHEN {} IS NOT DISTINCT FROM (e.x->>'read')::float8 THEN true \
                     ELSE {same} END",
                    read("t")
                ),
                false => same,
            }
        }
        None => format!("{} IS DISTINCT FROM {}", read("t"), read("n")),
    };
    let refused = |e| {
        let sent = xs.iter().map(|x| &x["n"][&b.value_col]);
        refusal(e, &measure.name.0, sent.zip(&labels))
    };
    // Rows each cell's UPDATE matched, by its 1-based ordinal.
    let mut hits = vec![0; diff.len()];
    let update =
        format!("UPDATE {t} t SET {v} = n.{v} FROM {src} WHERE {on} AND {guard} RETURNING e.i");
    let rows = tx.query(&update, &[&serde_json::to_string(&xs)?]);
    for r in rows.map_err(refused)? {
        hits[r.get::<_, i64>(0) as usize - 1] += 1;
    }

    // Added cells the UPDATE missed: INSERT where no row has their
    // dimensions. The data-modifying CTE runs once and the outer SELECT sees
    // the table as before it: the added cells whose row already existed.
    let added: Vec<usize> = (0..diff.len())
        .filter(|&i| hits[i] == 0 && diff[i].1.is_some() && (base.is_none() || diff[i].2.is_none()))
        .collect();
    let mut taken = vec![false; diff.len()];
    if !added.is_empty() {
        let cols: Vec<String> = b
            .dims
            .iter()
            .map(|(_, c)| ident(c))
            .chain(std::iter::once(v.clone()))
            .collect();
        let ncols: Vec<String> = cols.iter().map(|c| format!("n.{c}")).collect();
        let sub: Vec<&serde_json::Value> = added.iter().map(|&i| &xs[i]).collect();
        let insert = format!(
            "WITH ins AS (INSERT INTO {t} ({}) SELECT {} FROM {src} \
             WHERE NOT EXISTS (SELECT 1 FROM {t} t WHERE {on})) \
             SELECT e.i FROM {src} WHERE EXISTS (SELECT 1 FROM {t} t WHERE {on})",
            cols.join(", "),
            ncols.join(", ")
        );
        let rows = tx.query(&insert, &[&serde_json::to_string(&sub)?]);
        for r in rows.map_err(refused)? {
            taken[added[r.get::<_, i64>(0) as usize - 1]] = true;
        }
    }
    if base.is_none() {
        return Ok(());
    }
    let lost = (0..diff.len())
        .find(|&i| hits[i] > 1 || (hits[i] == 0 && (diff[i].2.is_some() || taken[i])));
    match lost {
        Some(i) => Err(StoreError::Conflict(format!(
            "bound cell {}[{}] was changed in the database since it was loaded; \
             reload and retry",
            measure.name.0, labels[i]
        ))),
        None => Ok(()),
    }
}

/// The error of a write of `cells` (the value sent and the cell's items) to
/// the table `measure` is bound to. When the table does not take a value, it
/// names the cell: the one whose value Postgres quotes, or the only one.
/// Other text that Postgres quotes, and what a trigger says (it has a
/// context), is not for whoever set the cell: it can be another row's.
fn refusal<'a>(
    e: postgres::Error,
    measure: &str,
    cells: impl ExactSizeIterator<Item = (&'a serde_json::Value, &'a String)>,
) -> StoreError {
    let said = (e.as_db_error())
        .filter(|d| d.code().code().starts_with("22") && d.where_().is_none())
        .map(|d| d.message());
    let Some(said) = said else { return e.into() };
    let n = cells.len();
    let quoted = |v: &serde_json::Value| {
        let sent = match v {
            serde_json::Value::String(s) => s.clone(),
            // jsonb writes an exponent out, as `f64` does.
            v if v.is_f64() => v.as_f64().unwrap_or_default().to_string(),
            v => v.to_string(),
        };
        said.contains(&format!("\"{sent}\""))
    };
    let mut named = cells.filter(|(v, _)| n == 1 || quoted(v));
    let cell = match named.next() {
        Some((v, at)) if quoted(v) || !said.contains('"') => format!("[{at}]"),
        None if !said.contains('"') => format!(", one of {n} cells,"),
        _ => return e.into(),
    };
    StoreError::Refused(format!("{measure}{cell} does not fit its table: {said}"))
}

/// A model store over one named model in a Postgres database.
pub struct PgModelStore {
    client: Client,
    model_id: i64,
    /// `improv.model_version.tx` as of this handle's last load or save;
    /// `save_model` refuses to commit if it moved. `None`: unchecked.
    loaded_tx: Option<i64>,
    /// What this handle last loaded or saved; `save_model` writes the diff
    /// against it. `None`: write everything, unchecked.
    loaded: Option<PgSnapshot>,
    /// See [`Self::has_bindings`].
    has_bindings: bool,
    /// `improv.measure` has the `format` column: not under a pg_improv
    /// older than 0.12.0, whose catalog this client leaves alone.
    has_format: bool,
}

/// A connection of its own that says when a model changed
/// ([`PgModelStore::listen`]).
///
/// Where pg_improv 0.15+ is installed it `LISTEN`s on the model's channel
/// (`improv_<id>`), which is notified at the commit of every transaction that
/// moved the model's version, applied its inputs or wrote its results, with
/// `<tx>.<data_gen>` as the payload. Elsewhere nothing announces what SQL
/// does to a bound table, so it looks: [`Listener::wait`] reads the version
/// and the rows, and says what moved in the same way.
pub struct Listener {
    client: Client,
    /// `None`: it is told.
    watch: Option<Watch>,
}

/// What a [`Listener`] that looks saw last.
struct Watch {
    model_id: i64,
    /// The version and the [`bound_sums`]. `None` before the first look.
    seen: Option<(i64, Sums)>,
    /// [`Heard::data`]: when it last found other rows, in milliseconds, so
    /// that no two listeners give one number for different rows.
    data: i64,
    /// It reads no bound table before this.
    due: Instant,
}

/// The least time a [`Listener`] rests after a look; four times what the
/// look took when that is longer, so that a large table does not keep the
/// database busy.
const REST: Duration = Duration::from_secs(1);

/// A [`Listener`] that looks reads the version this often while it rests: it
/// stands in for a caller's own poll of that.
const VERSION_EVERY: Duration = Duration::from_secs(2);

/// How often, in milliseconds, a bound table that cannot be looked at counts
/// as changed.
const UNKNOWN_MS: i64 = 60_000;

/// The session of a [`Listener`] that looks. It reads what a load reads, and
/// gives up on a table that is locked against reading (by an `ALTER TABLE`,
/// say). [`rows_sum`] has to come out the same each time for a table nobody
/// writes, and a `sum` of floats depends on the order they are added in: on
/// which worker, or which end of the table, comes first.
const LOOK_SESSION: &str = "SET TimeZone = 'UTC'; SET DateStyle = 'ISO'; \
     SET default_transaction_read_only = on; SET lock_timeout = '100ms'; \
     SET max_parallel_workers_per_gather = 0; SET synchronize_seqscans = off";

/// One number for all that `select` returns, in whatever order: the sum of
/// its rows' hashes. Rows that differ give another one, but for a chance of
/// one in 2^64.
fn rows_sum(c: &mut Client, select: &str) -> std::result::Result<String, postgres::Error> {
    let sum = format!(
        "SELECT coalesce(sum(hashtextextended((r.*)::text COLLATE \"C\", 0)), 0)::text \
         FROM ({select}) r"
    );
    Ok(c.query_one(&sum, &[])?.get(0))
}

/// The query each bound measure is read with, and its [`rows_sum`] or why
/// that cannot be had (a column dropped, a right withdrawn).
type Sums = Vec<(String, std::result::Result<String, String>)>;

/// The [`Sums`] of model `mid`. A table that is locked keeps its sum of
/// `before`: a load would wait for it.
fn bound_sums(c: &mut Client, mid: i64, before: Option<&Sums>) -> Sums {
    let selects = match bound_selects(c, mid) {
        Ok(s) => s,
        Err(e) => return vec![(String::new(), Err(e.to_string()))],
    };
    let locked = Some(&postgres::error::SqlState::LOCK_NOT_AVAILABLE);
    let was = |select: &str| {
        let mut sums = before.into_iter().flatten();
        sums.find(|(s, _)| s == select).map(|(_, sum)| sum.clone())
    };
    let mut sums = Vec::with_capacity(selects.len());
    for select in selects {
        let sum = match rows_sum(c, &select) {
            Ok(sum) => Ok(sum),
            Err(e) if e.code() == locked => was(&select).unwrap_or(Ok(String::new())),
            Err(e) => Err(StoreError::from(e).to_string()),
        };
        sums.push((select, sum));
    }
    sums
}

/// What a load reads each bound measure of model `mid` with.
fn bound_selects(c: &mut Client, mid: i64) -> Result<Vec<String>> {
    let rows = c.query(
        "SELECT format('%I.%I', n.nspname, c.relname), b.value_col, b.dim_cols::text, b.agg, \
                m.value_type \
         FROM improv.binding b JOIN pg_class c ON c.oid = b.rel \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         JOIN improv.measure m ON m.model_id = b.model_id AND m.id = b.measure_id \
         WHERE b.model_id = $1 ORDER BY b.measure_id",
        &[&mid],
    )?;
    rows.iter()
        .map(|r| {
            let dims: BTreeMap<String, String> = serde_json::from_str(r.get(2))?;
            let dims: Vec<&str> = dims.values().map(String::as_str).collect();
            select_bound(r.get(0), &dims, r.get(1), r.get(3), vt_parse(r.get(4))?)
        })
        .collect()
}

/// One notification: the model's version (`improv.model_version.tx`)
/// and its data generation (`improv.stale.data_gen`, or a number that a
/// [`Listener`] that looks makes up), as of the commit that sent it. A
/// version move is a structural change or a store's save; a data move is
/// inputs applied or results written. Opaque otherwise: compare for equality.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    pub tx: i64,
    pub data: i64,
}

impl Heard {
    /// A payload `<tx>.<data_gen>` (or a bare `<tx>`, data 0).
    fn parse(p: &str) -> Option<Heard> {
        let (tx, data) = p.split_once('.').unwrap_or((p, "0"));
        Some(Heard {
            tx: tx.parse().ok()?,
            data: data.parse().ok()?,
        })
    }
}

impl Listener {
    /// Connect to `conn` (a connection string without `?model=`) and
    /// `LISTEN` on model `model_id`'s channel, or, where nothing is sent
    /// (`look`), get ready to look. That first happens in [`Self::wait`].
    fn connect(conn: &str, model_id: i64, look: bool) -> Result<Listener> {
        let mut client = tls::connect(conn).map_err(|e| {
            StoreError::Pg(match e {
                tls::ConnectError::Refused(m) => m,
                tls::ConnectError::Tls(m) => format!("postgres connect failed: {m}"),
                tls::ConnectError::Driver(_) => "postgres connect failed (connection error)".into(),
            })
        })?;
        let listen = format!("LISTEN improv_{model_id}");
        client.batch_execute(if look { LOOK_SESSION } else { &listen })?;
        let watch = look.then(|| Watch {
            model_id,
            seen: None,
            data: 0,
            due: Instant::now(),
        });
        Ok(Listener { client, watch })
    }

    /// When this listener will look next, if it is one that has to (see
    /// [`Listener`]): each look reads the bound tables, so a caller nobody
    /// waits on may put off the [`Self::wait`] that does. `None` for one
    /// that is told, which has to keep waiting: notifications pile up in
    /// the server until they are read.
    pub fn looks_at(&self) -> Option<Instant> {
        self.watch.as_ref().map(|w| w.due)
    }

    /// Wait up to `timeout` for notifications; what they carry, in order
    /// (empty when none came; a payload that is not one is skipped). `Err`
    /// when the connection is gone: open another to keep listening.
    ///
    /// One that looks reads the version, and the rows once it has rested,
    /// if that is within `timeout`. Its first look always says that the rows
    /// moved: they may have since the caller loaded them.
    pub fn wait(&mut self, timeout: Duration) -> Result<Vec<Heard>> {
        use postgres::fallible_iterator::FallibleIterator;
        if let Some(due) = self.looks_at() {
            let rest = due.saturating_duration_since(Instant::now());
            let nap = rest.min(timeout).min(VERSION_EVERY);
            std::thread::sleep(nap);
            return self.look(nap == rest);
        }
        let mut out = Vec::new();
        let first = self.client.notifications().timeout_iter(timeout).next()?;
        if let Some(m) = first {
            out.extend(Heard::parse(m.payload()));
            // Then what is queued already, without waiting again.
            let mut n = self.client.notifications();
            let mut queued = n.iter();
            while let Some(m) = queued.next()? {
                out.extend(Heard::parse(m.payload()));
            }
        }
        if out.is_empty() && self.client.is_closed() {
            return Err(StoreError::Pg("the listening connection closed".into()));
        }
        Ok(out)
    }

    /// Read the version and, with `rows`, the bound tables: what moved since
    /// the last look.
    fn look(&mut self, rows: bool) -> Result<Vec<Heard>> {
        let Some(w) = &mut self.watch else {
            return Ok(Vec::new());
        };
        let start = Instant::now();
        let tx = version(&mut self.client, w.model_id, false)?;
        let mut moved = w.seen.as_ref().is_some_and(|(seen, _)| *seen != tx);
        let before = w.seen.take().map(|(_, sums)| sums);
        let sums = match &before {
            Some(sums) if !rows => sums.clone(),
            _ => bound_sums(&mut self.client, w.model_id, before.as_ref()),
        };
        if self.client.is_closed() {
            return Err(StoreError::Pg("the listening connection closed".into()));
        }
        let now = chrono::Utc::now().timestamp_millis();
        // A load may still read what has no sum (one that takes longer than
        // the role's statement_timeout, say): have it try now and then.
        let unknown = now - w.data >= UNKNOWN_MS && sums.iter().any(|(_, s)| s.is_err());
        if unknown || before.is_none_or(|b| b != sums) {
            moved = true;
            w.data = now.max(w.data + 1);
        }
        if rows {
            w.due = Instant::now() + REST.max(start.elapsed() * 4);
        }
        w.seen = Some((tx, sums));
        let heard = Heard { tx, data: w.data };
        Ok(moved.then_some(heard).into_iter().collect())
    }
}

/// Why a save with number formats fails on a catalog without the column.
const NO_FORMAT_COLUMN: &str = "this database's improv.measure has no format column, so \
     number formats cannot be saved: update the extension (ALTER EXTENSION pg_improv UPDATE, \
     0.12.0 or later), or set the measures back to General";

impl PgModelStore {
    /// Connect to `postgres://…?model=<name>` and open (or create) that model.
    /// Creates the `improv.*` catalog ([`CATALOG_SQL`]) if it is missing.
    pub fn open(url: &str) -> Result<Self> {
        let (client, name) = dial(url)?;
        Self::open_on(client, &name)
    }

    /// [`Self::open`], or `None`, writing nothing, when the database has no
    /// model of that name.
    pub fn open_existing(url: &str) -> Result<Option<Self>> {
        let (mut client, name) = dial(url)?;
        match find_model(&mut client, &name)? {
            Some(_) => Self::open_on(client, &name).map(Some),
            None => Ok(None),
        }
    }

    fn open_on(mut client: Client, name: &str) -> Result<Self> {
        // As pg_improv's worker reads them: a date is midnight UTC, and a
        // date dimension names its items one way, whatever the role's or
        // the server's own settings.
        client.batch_execute("SET TimeZone = 'UTC'; SET DateStyle = 'ISO'")?;
        // The newest catalog objects: an older catalog is upgraded in place
        // (CATALOG_SQL is idempotent). The extension's catalog is its own:
        // an older pg_improv's gains the format column from its update.
        const HAS_FORMAT: &str = "EXISTS (SELECT 1 FROM pg_attribute \
             WHERE attrelid = to_regclass('improv.measure') AND attname = 'format' \
             AND NOT attisdropped)";
        let installed = format!(
            "SELECT to_regprocedure('improv.mint_items(bigint, bigint[], text[])') IS NOT NULL \
             AND to_regclass('improv.lambda') IS NOT NULL AND ({HAS_FORMAT} \
             OR EXISTS (SELECT 1 FROM pg_extension WHERE extname = 'pg_improv'))"
        );
        if !client.query_one(&installed, &[])?.get::<_, bool>(0) {
            // A session lock, so the check below starts a new transaction
            // and sees a catalog another client installed meanwhile: its
            // DDL rerun against that client's writes would deadlock.
            client.execute("SELECT pg_advisory_lock(hashtext('improv.catalog'))", &[])?;
            if !client.query_one(&installed, &[])?.get::<_, bool>(0) {
                client.batch_execute(&format!("BEGIN; {CATALOG_SQL} COMMIT;"))?;
            }
            client.execute("SELECT pg_advisory_unlock(hashtext('improv.catalog'))", &[])?;
        }
        let model_id: i64 = match find_model(&mut client, name)? {
            Some(id) => id,
            None => {
                let name = decoded(name);
                client.execute(
                    "INSERT INTO improv.model(name) VALUES ($1) ON CONFLICT (name) DO NOTHING",
                    &[&name],
                )?;
                // A statement of its own: the INSERT's snapshot lacks a row
                // that another client made while it waited for that client.
                client
                    .query_one("SELECT id FROM improv.model WHERE name = $1", &[&name])?
                    .get(0)
            }
        };
        // Under pg_improv's row security a role that may not act as the
        // model's owner sees none of its items or cells: refuse to open it
        // rather than load an empty model (whose save would fail anyway).
        // The plain catalog (no extension) has no owner: anyone may open.
        // (Two queries: Postgres resolves `m.owner` when it parses, even in
        // a branch that never runs.)
        let has_owner: bool = client
            .query_one(
                "SELECT to_regprocedure('improv.may_act_as(regrole)') IS NOT NULL",
                &[],
            )?
            .get(0);
        if has_owner {
            let denied: Option<String> = client
                .query_one(
                    "SELECT CASE WHEN improv.may_act_as(m.owner) THEN NULL ELSE m.owner::text END \
                     FROM improv.model m WHERE m.id = $1",
                    &[&model_id],
                )?
                .get(0);
            if let Some(owner) = denied {
                return Err(StoreError::Pg(format!(
                    "permission denied for improv model \"{name}\": only its owner, {owner}, \
                     or a role that may act as it may open it"
                )));
            }
        }
        client.execute(
            "INSERT INTO improv.model_version(model_id) VALUES ($1) ON CONFLICT DO NOTHING",
            &[&model_id],
        )?;
        let has_format = client
            .query_one(&format!("SELECT {HAS_FORMAT}"), &[])?
            .get(0);
        Ok(PgModelStore {
            client,
            model_id,
            loaded_tx: None,
            loaded: None,
            has_bindings: false,
            has_format,
        })
    }

    /// The model's access policies (Cedar text and groups JSON) as
    /// pg_improv 0.13+ stores them in `improv.policy`: `None` when none are
    /// set. Only a role that may act as the model's owner, or that the
    /// policies allow `Admin`, may read them (`improv.policies`); a plain
    /// catalog (no extension) or an older pg_improv has none.
    pub fn load_policies(&mut self) -> Result<Option<StoredPolicies>> {
        if !self.has_policies()? {
            return Ok(None);
        }
        // A cleared document has a row with a NULL text: none.
        let row = self.client.query_opt(
            "SELECT p.version, p.policies, coalesce(p.groups, '') \
             FROM improv.model m, improv.policies(m.name) p \
             WHERE m.id = $1 AND p.policies IS NOT NULL",
            &[&self.model_id],
        )?;
        let Some(r) = row else { return Ok(None) };
        Ok(Some(StoredPolicies {
            version: r.get(0),
            text: r.get(1),
            groups: r.get(2),
        }))
    }

    /// The policies' version: how many times they were set or cleared (0:
    /// never, or no pg_improv 0.13+). Read through `improv.policy`'s
    /// row-level security, so a role that may not act as the owner reads 0
    /// here; pg_improv enforces the policies for it either way.
    pub fn policy_version(&mut self) -> Result<i64> {
        if !self.has_policies()? {
            return Ok(0);
        }
        Ok(self
            .client
            .query_one(
                "SELECT coalesce((SELECT version FROM improv.policy WHERE model_id = $1), 0)",
                &[&self.model_id],
            )?
            .get(0))
    }

    /// Set (or, with `None`, clear) the model's access policies through
    /// pg_improv's `improv.set_policies`, which validates them, checks the
    /// caller may (it may act as the owner, or the policies allow it
    /// `Admin`) and audits the change. Returns the new version. Refused
    /// without pg_improv 0.13 or later: a plain catalog cannot enforce
    /// them.
    pub fn save_policies(&mut self, policies: Option<(&str, &str)>) -> Result<i64> {
        if !self.has_policies()? {
            return Err(StoreError::Pg(
                "this database has no pg_improv 0.13 or later (CREATE EXTENSION pg_improv, or \
                 ALTER EXTENSION pg_improv UPDATE), which keeps and enforces a Postgres model's \
                 access policies"
                    .into(),
            ));
        }
        let (text, groups) = policies.unzip();
        Ok(self
            .client
            .query_one(
                "SELECT improv.set_policies(m.name, $2, $3) FROM improv.model m WHERE m.id = $1",
                &[&self.model_id, &text, &groups],
            )?
            .get(0))
    }

    /// Whether pg_improv's policy functions are installed here (0.13+).
    fn has_policies(&mut self) -> Result<bool> {
        Ok(self
            .client
            .query_one(
                "SELECT to_regprocedure('improv.set_policies(text, text, text)') IS NOT NULL",
                &[],
            )?
            .get(0))
    }

    /// A second connection to the same database that says when this model
    /// changed ([`Listener`]). pg_improv 0.15+ notifies every move of the
    /// model's version, from every writer, by a trigger on
    /// `improv.model_version`. Without it (no pg_improv, an older one, or the
    /// trigger disabled) the listener looks for itself when the model has
    /// bound measures. Else `None`: nothing changes a cell without moving
    /// [`Self::tx_high_water`], so poll that, and listen once
    /// [`Self::has_bindings`]. `url` is the one this handle was opened with.
    pub fn listen(&mut self, url: &str) -> Result<Option<Listener>> {
        let row = self.client.query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger \
             WHERE tgrelid = pg_catalog.to_regclass('improv.model_version') \
             AND tgname = 'version_moved' AND tgenabled <> 'D'), \
             EXISTS (SELECT 1 FROM improv.binding WHERE model_id = $1)",
            &[&self.model_id],
        )?;
        let (notifies, bound): (bool, bool) = (row.get(0), row.get(1));
        if !notifies && !bound {
            return Ok(None);
        }
        let (conn, _) = split_model_url(url)?;
        Listener::connect(&conn, self.model_id, !notifies).map(Some)
    }

    /// The model's current `improv.model_version.tx`, read live.
    pub fn tx_high_water(&mut self) -> Result<i64> {
        let row = self.client.query_one(
            "SELECT tx, EXISTS (SELECT 1 FROM improv.binding b WHERE b.model_id = v.model_id) \
             FROM improv.model_version v WHERE v.model_id = $1",
            &[&self.model_id],
        )?;
        self.has_bindings = row.get(1);
        Ok(row.get(0))
    }

    /// Whether a measure was bound to a table at the last
    /// [`Self::tx_high_water`]. SQL then changes cells without moving that;
    /// [`Self::listen`] says when.
    pub fn has_bindings(&self) -> bool {
        self.has_bindings
    }

    /// The version this handle last loaded or saved at (`None` if neither).
    pub fn loaded_tx(&self) -> Option<i64> {
        self.loaded_tx
    }

    /// Adopt `tx` as the base `save_model` checks against; `None` saves
    /// unconditionally.
    pub fn set_loaded_tx(&mut self, tx: Option<i64>) {
        self.loaded_tx = tx;
    }

    /// What this handle last loaded or saved: the base `save_model` diffs
    /// against (`None` if neither).
    pub fn snapshot(&self) -> Option<&PgSnapshot> {
        self.loaded.as_ref()
    }

    /// Adopt `snapshot` (e.g. from the handle that loaded) as the save base;
    /// `None` makes `save_model` write the whole model, unchecked.
    pub fn set_snapshot(&mut self, snapshot: Option<PgSnapshot>) {
        self.loaded = snapshot;
    }

    /// Move this handle's snapshot out (leaving it with none), so a caller
    /// carrying it across handles need not copy it.
    pub fn take_snapshot(&mut self) -> Option<PgSnapshot> {
        self.loaded.take()
    }

    /// Re-read the model after a [`StoreError::Conflict`].
    pub fn reload_model(&mut self) -> Result<Model> {
        self.load_model()
    }

    /// Read the whole model (structure, unbound cells, bound fact tables) from
    /// one consistent snapshot.
    pub fn load_model(&mut self) -> Result<Model> {
        self.load(None)
    }

    /// Like [`Self::load_model`], but only the cells of `measure_ids` and
    /// their dependency closure. Saving the result through this handle
    /// writes only what changed against what it loaded, so the cells it did
    /// not load are left alone.
    pub fn load_partial(&mut self, measure_ids: &[MeasureId]) -> Result<Model> {
        self.load(Some(measure_ids))
    }

    fn load(&mut self, roots: Option<&[MeasureId]>) -> Result<Model> {
        let mid = self.model_id;
        let mut tx = self
            .client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()?;
        let tx_now = version(&mut tx, mid, false)?;
        let mut model = Model::new();
        for r in tx.query(
            "SELECT id, name FROM improv.category WHERE model_id = $1 ORDER BY id",
            &[&mid],
        )? {
            model.add_category(CategoryId(id32(r.get(0))?), r.get::<_, String>(1));
        }
        for r in tx.query(
            "SELECT id, category_id, name FROM improv.item WHERE model_id = $1 ORDER BY id",
            &[&mid],
        )? {
            let (id, cat) = (ItemId(id32(r.get(0))?), CategoryId(id32(r.get(1))?));
            model.add_item(id, cat, r.get::<_, String>(2));
        }
        let (mut dsl, mut unreadable) = (Vec::new(), Vec::new());
        let format = if self.has_format {
            "format::text"
        } else {
            "NULL::text"
        };
        for r in tx.query(
            &format!(
                "SELECT id, name, value_type, kind, formula, description, categories, {format} \
                 FROM improv.measure WHERE model_id = $1 ORDER BY id"
            ),
            &[&mid],
        )? {
            let id = MeasureId(id32(r.get(0))?);
            let kind = match r.get::<_, &str>(3) {
                "derived" => {
                    let f: Option<String> = r.get(4);
                    let f = f.ok_or_else(|| {
                        StoreError::Integrity(format!("derived measure {} has no formula", id.0))
                    })?;
                    match Formula::from_json(&f) {
                        Ok(Some(f)) => MeasureKind::Derived(f),
                        Ok(None) => {
                            unreadable.push((id, "its stored formula nests too deeply to load"));
                            MeasureKind::Input
                        }
                        // DSL text (what `improv.define` writes): parsed once
                        // every measure name is known.
                        Err(_) => {
                            dsl.push((id, f));
                            MeasureKind::Input
                        }
                    }
                }
                _ => MeasureKind::Input,
            };
            let categories = r
                .get::<_, Vec<i64>>(6)
                .into_iter()
                .map(|c| id32(c).map(CategoryId))
                .collect::<Result<_>>()?;
            model.add_measure(Measure {
                id,
                name: Name(r.get(1)),
                value_type: vt_parse(r.get(2))?,
                categories,
                kind,
                description: r.get(5),
                // Presentation only: one this release cannot read is General.
                format: r
                    .get::<_, Option<String>>(7)
                    .and_then(|f| serde_json::from_str(&f).ok()),
            });
        }
        if let Some(r) = tx.query_opt(
            "SELECT blob::text FROM improv.meta WHERE model_id = $1",
            &[&mid],
        )? {
            let meta: Meta = improv_core_model::json::from_str(r.get(0))?;
            model.external_fns = meta.external_fns;
            model.external_calls = meta.external_calls;
            model.scenarios = meta.scenarios;
            model.sql_sources = meta.sql_sources;
            // Saved before improv.lambda existed; the table's rows win.
            model.lambdas = meta.lambdas;
        }
        let lambdas = tx
            .query(
                "SELECT id, definition FROM improv.lambda WHERE model_id = $1 ORDER BY id",
                &[&mid],
            )?
            .iter()
            .map(|r| Ok((id32(r.get(0))?, r.get::<_, String>(1))))
            .collect::<Result<Vec<_>>>()?;
        // The legacy blob's lambdas are not stored rows: the next save
        // writes them to improv.lambda.
        let legacy = lambdas.is_empty() && !model.lambdas.is_empty();
        if !lambdas.is_empty() {
            model.lambdas.clear();
            model
                .load_lambdas(&lambdas)
                .map_err(StoreError::Integrity)?;
        }
        // Text formulas last: they may call any lambda.
        for (id, text) in dsl {
            let f = match parse_formula_text(&model, &text) {
                Ok(f) => f,
                Err(e) if e.is_limit() => {
                    unreadable.push((id, "its stored formula is past the formula limits"));
                    continue;
                }
                Err(e) => {
                    return Err(StoreError::Integrity(format!(
                        "measure {}: bad formula {text:?}: {e}",
                        id.0
                    )))
                }
            };
            if let Some(m) = model.measures.get_mut(&id) {
                m.kind = MeasureKind::Derived(f);
            }
        }
        // Saved before the formula limits: the model still opens.
        for (id, why) in unreadable {
            if let Some(m) = model.measures.get_mut(&id) {
                m.mark_unreadable(why);
            }
        }
        for r in tx.query(
            "SELECT layout::text FROM improv.view WHERE model_id = $1",
            &[&mid],
        )? {
            model.add_view(serde_json::from_str(r.get(0))?);
        }

        // Cells: only the closure's, filtered in the database.
        let keep: Option<HashSet<MeasureId>> = roots.map(|r| model.measure_dependency_closure(r));
        let filter: Option<Vec<i64>> = keep
            .as_ref()
            .map(|k| k.iter().map(|m| i64::from(m.0)).collect());
        for r in tx.query(
            "SELECT measure_id, coord::text, value::text FROM improv.cell \
             WHERE model_id = $1 AND ($2::int8[] IS NULL OR measure_id = ANY($2))",
            &[&mid, &filter],
        )? {
            let m = MeasureId(id32(r.get(0))?);
            let vt = value_type_of(&model, m)?;
            let dims: BTreeMap<CategoryId, ItemId> = serde_json::from_str(r.get(1))?;
            // A value of another type (improv-server before 0.15.1 took a
            // number for a true/false or a date measure) is an error to see
            // and fix, not a model that won't open.
            let v = json_to_value(vt, &serde_json::from_str(r.get(2))?)
                .unwrap_or_else(|_| ValueError::new(ValueErrorKind::TypeMismatch).into());
            model.set_input(m, Coordinate { dims }, v);
        }
        // The unbound cells as read; the rest of `model.inputs` is bound.
        let cells = model.inputs.clone();

        // Bound cells: dimension values map to items by name. Values with no
        // item are minted by `improv.mint_items` (the one minter, shared with
        // the pg_improv extension) once this snapshot closes: it must see
        // concurrent mints, so it runs read-committed, not in this snapshot.
        let mut names: HashMap<(CategoryId, String), ItemId> = model
            .items
            .values()
            .map(|i| ((i.category, i.name.0.clone()), i.id))
            .collect();
        let bound = bindings(&mut tx, &model, mid)?;
        let mut rows = Vec::new();
        for (bi, b) in bound.iter().enumerate() {
            if keep.as_ref().is_some_and(|k| !k.contains(&b.measure)) {
                continue;
            }
            let vt = value_type_of(&model, b.measure)?;
            let cols: Vec<&str> = b.dims.iter().map(|(_, c)| c.as_str()).collect();
            let sql = select_bound(&b.table, &cols, &b.value_col, b.agg.as_deref(), vt)?;
            'row: for r in tx.query(&sql, &[])? {
                // NULL value: no cell. NULL dimension: the row is ignored.
                let Some(v) = r.get::<_, Option<&str>>(b.dims.len()) else {
                    continue;
                };
                let mut dims = Vec::with_capacity(b.dims.len());
                for (i, (cat, _)) in b.dims.iter().enumerate() {
                    let Some(name) = r.get::<_, Option<String>>(i) else {
                        continue 'row;
                    };
                    dims.push((*cat, name));
                }
                rows.push((bi, dims, bound_value(vt, v)?));
            }
        }
        tx.commit()?;
        let new: BTreeSet<&(CategoryId, String)> = rows
            .iter()
            .flat_map(|(_, dims, _)| dims)
            .filter(|k| !names.contains_key(*k))
            .collect();
        if !new.is_empty() {
            let (cats, new): (Vec<i64>, Vec<&str>) = new
                .into_iter()
                .map(|(c, n)| (i64::from(c.0), n.as_str()))
                .unzip();
            for r in self.client.query(
                "SELECT category_id, name, id FROM improv.mint_items($1, $2::int8[], $3::text[])",
                &[&mid, &cats, &new],
            )? {
                let (cat, id) = (CategoryId(id32(r.get(0))?), ItemId(id32(r.get(2))?));
                let name: String = r.get(1);
                model.add_item(id, cat, name.clone());
                names.insert((cat, name), id);
            }
            // The function returns them in no order. By id, as the next load
            // will list them: it is what PREV and LAST walk.
            for c in model.categories.values_mut() {
                c.items.sort_unstable();
            }
        }
        for (bi, dims, v) in rows {
            let b = &bound[bi];
            let mut coord = Coordinate::new();
            for k in &dims {
                let item = names.get(k).ok_or_else(|| {
                    StoreError::Integrity(format!("improv.mint_items returned no id for {:?}", k.1))
                })?;
                coord = coord.with(k.0, *item);
            }
            if model.inputs.insert((b.measure, coord), v).is_some() {
                return Err(StoreError::Integrity(format!(
                    "{} has two rows for one coordinate of measure {}",
                    b.table, b.measure.0
                )));
            }
        }
        self.loaded_tx = Some(tx_now);
        let mut snap = PgSnapshot::new(&model, cells);
        if legacy {
            snap.lambdas.clear();
            snap.ids.insert("lambda", HashSet::new());
        }
        self.loaded = Some(snap);
        Ok(model)
    }

    /// Persist the model in ONE transaction and bump `improv.model_version`.
    ///
    /// The save is a diff against this handle's snapshot (what it last loaded
    /// or saved): structure rows are upserted, and only rows the snapshot
    /// held but the model dropped are deleted (rows another client added
    /// survive); input cells added, changed or removed since are written,
    /// bound ones to their fact table under a per-cell optimistic guard
    /// (a removed one's value column is set to NULL, the row kept), unbound
    /// ones to `improv.cell`. Without a snapshot ([`Self::set_snapshot`]) the
    /// whole model is written unchecked and rows it lacks are deleted.
    ///
    /// Optimistic concurrency: fails with [`StoreError::Conflict`], writing
    /// nothing, if the version moved since this handle loaded or saved, or a
    /// bound cell it writes was changed in the database since.
    pub fn save_model(&mut self, model: &Model) -> Result<()> {
        self.save(model, None, true)
    }

    /// [`Self::save_changes`] of cells alone: only `cells` are written. A
    /// cell of a measure the database does not hold is a
    /// [`StoreError::Integrity`] error.
    pub fn save_cells(&mut self, model: &Model, cells: &[(MeasureId, Coordinate)]) -> Result<()> {
        self.save(model, Some(cells), false)
    }

    /// Persist what changed since this handle's last load or save: each of
    /// `cells` gets its value in `model.inputs`, or is removed if the model
    /// has none; with `structure`, every category, item, measure, view,
    /// LAMBDA and the meta blob are written as `save_model` writes them,
    /// dropped ones deleted, with a dropped measure's unbound cells. No
    /// other cell is read or written, and the snapshot is updated in place,
    /// so the cost is O(cells + structure), not O(model).
    ///
    /// The caller names every cell it changed and sets `structure` if it
    /// changed anything else; naming an unchanged cell is harmless. Same
    /// transaction, conflict checks and encoding as `save_model`: refused
    /// with [`StoreError::Conflict`], writing nothing, if the version moved
    /// since this handle loaded or saved, or a bound cell it writes was
    /// changed in the database since.
    pub fn save_changes(
        &mut self,
        model: &Model,
        cells: &[(MeasureId, Coordinate)],
        structure: bool,
    ) -> Result<()> {
        self.save(model, Some(cells), structure)
    }

    /// The one save path: every cell (`only` = `None`) or just `only`, and
    /// the structure if `structure`.
    fn save(
        &mut self,
        model: &Model,
        only: Option<&[(MeasureId, Coordinate)]>,
        structure: bool,
    ) -> Result<()> {
        let mid = self.model_id;
        let mut tx = self.client.transaction()?;
        let cur = version(&mut tx, mid, true)?;
        if self.loaded_tx.is_some_and(|l| l != cur) {
            return Err(StoreError::Conflict(CONFLICT_MSG.into()));
        }
        let base = self.loaded.as_ref();
        if structure {
            delete_dropped_structure(&mut tx, mid, model, base)?;
        }
        // After the deletes: a dropped measure's binding is no longer one.
        let bound = bindings(&mut tx, model, mid)?;
        if structure {
            let (ids, names): (Vec<i64>, Vec<&str>) = model
                .categories
                .values()
                .map(|c| (i64::from(c.id.0), c.name.0.as_str()))
                .unzip();
            tx.execute(
                "INSERT INTO improv.category(model_id, id, name) \
             SELECT $1, * FROM unnest($2::int8[], $3::text[]) \
             ON CONFLICT (model_id, id) DO UPDATE SET name = EXCLUDED.name",
                &[&mid, &ids, &names],
            )?;
            write_items(&mut tx, mid, model, base, &bound)?;

            if !self.has_format && model.measures.values().any(|m| m.format.is_some()) {
                return Err(StoreError::Pg(NO_FORMAT_COLUMN.into()));
            }
            // The format ($9) only where the column exists.
            let (col, val, set) = if self.has_format {
                (
                    ", format",
                    ", $9::text::jsonb",
                    ", format = EXCLUDED.format",
                )
            } else {
                ("", "", "")
            };
            let upsert = tx.prepare(&format!(
                "INSERT INTO improv.measure \
             (model_id, id, name, value_type, kind, formula, description, categories{col}) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8{val}) \
             ON CONFLICT (model_id, id) DO UPDATE SET name = EXCLUDED.name, \
             value_type = EXCLUDED.value_type, kind = EXCLUDED.kind, \
             formula = EXCLUDED.formula, description = EXCLUDED.description, \
             categories = EXCLUDED.categories{set}",
            ))?;
            for m in model.measures.values() {
                let format = m.format.as_ref().map(serde_json::to_string).transpose()?;
                let (kind, formula) = match &m.kind {
                    MeasureKind::Input => ("input", None),
                    MeasureKind::Derived(f) => {
                        ("derived", Some(improv_core_model::json::to_string(f)?))
                    }
                };
                let cats: Vec<i64> = m.categories.iter().map(|c| i64::from(c.0)).collect();
                let id = i64::from(m.id.0);
                let vt = vt_name(m.value_type);
                let params: [&(dyn postgres::types::ToSql + Sync); 9] = [
                    &mid,
                    &id,
                    &m.name.0,
                    &vt,
                    &kind,
                    &formula,
                    &m.description,
                    &cats,
                    &format,
                ];
                tx.execute(&upsert, &params[..8 + usize::from(self.has_format)])?;
            }

            let (mut ids, mut names, mut layouts) = (Vec::new(), Vec::new(), Vec::new());
            for v in model.views.values() {
                ids.push(i64::from(v.id.0));
                names.push(v.name.0.as_str());
                layouts.push(serde_json::to_string(v)?);
            }
            tx.execute(
            "INSERT INTO improv.view(model_id, id, name, layout) \
             SELECT $1, i, n, l::jsonb FROM unnest($2::int8[], $3::text[], $4::text[]) u(i, n, l) \
             ON CONFLICT (model_id, id) DO UPDATE SET name = EXCLUDED.name, layout = EXCLUDED.layout",
            &[&mid, &ids, &names, &layouts],
        )?;
            delete_dropped(&mut tx, mid, "view", &ids, base.map(|s| &s.ids["view"]))?;

            // Lambdas: one improv.lambda row each, as JSON. Only those this
            // client changed are written, so a row improv.define wrote as text
            // keeps its text.
            let stored = base.map(|s| &s.lambdas);
            let ids: Vec<i64> = model.lambdas.keys().map(|i| i64::from(*i)).collect();
            let (mut up, mut names, mut defs) = (Vec::new(), Vec::new(), Vec::new());
            for (id, l) in &model.lambdas {
                if stored.is_some_and(|s| s.get(id) == Some(l)) {
                    continue;
                }
                up.push(i64::from(*id));
                names.push(l.name.0.as_str());
                defs.push(improv_core_model::json::to_string(l)?);
            }
            tx.execute(
                "INSERT INTO improv.lambda(model_id, id, name, definition) \
             SELECT $1, i, n, d FROM unnest($2::int8[], $3::text[], $4::text[]) u(i, n, d) \
             ON CONFLICT (model_id, id) DO UPDATE SET name = EXCLUDED.name, \
             definition = EXCLUDED.definition",
                &[&mid, &up, &names, &defs],
            )?;
            delete_dropped(&mut tx, mid, "lambda", &ids, base.map(|s| &s.ids["lambda"]))?;

            let blob = serde_json::json!({
                "external_fns": model.external_fns,
                "external_calls": model.external_calls,
                "scenarios": model.scenarios,
                "sql_sources": model.sql_sources,
            })
            .to_string();
            tx.execute(
                "INSERT INTO improv.meta(model_id, blob) VALUES ($1, $2::text::jsonb) \
             ON CONFLICT (model_id) DO UPDATE SET blob = EXCLUDED.blob",
                &[&mid, &blob],
            )?;
        }

        // Bound cells: values only, never DDL (see `write_bound`).
        let bound_set: HashSet<MeasureId> = bound.iter().map(|b| b.measure).collect();
        let only: Option<BTreeSet<&(MeasureId, Coordinate)>> = only.map(|c| c.iter().collect());
        let full_cells = if let Some(keys) = &only {
            check_measures_saved(&mut tx, mid, model, keys)?;
            for b in bound
                .iter()
                .filter(|b| keys.iter().any(|k| k.0 == b.measure))
            {
                write_bound(&mut tx, model, b, base, Some(keys))?;
            }
            write_named_cells(&mut tx, mid, model, keys, &bound_set, base)?;
            if structure {
                delete_cells_of_dropped(&mut tx, mid, model, base)?;
            }
            None
        } else {
            for b in &bound {
                write_bound(&mut tx, model, b, base, None)?;
            }
            // Unbound cells: with a snapshot, upsert those added or changed since
            // and delete those removed; without, improv.cell ends up holding
            // exactly the model's.
            let cells: HashMap<(MeasureId, Coordinate), Value> = model
                .inputs
                .iter()
                .filter(|((m, _), _)| !bound_set.contains(m))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            let (mut ms, mut coords, mut vals) = (Vec::new(), Vec::new(), Vec::new());
            for (k @ (m, coord), v) in &cells {
                if base.is_some_and(|s| s.cells.get(k) == Some(v)) {
                    continue;
                }
                ms.push(i64::from(m.0));
                coords.push(serde_json::to_string(&coord.dims)?);
                vals.push(value_to_json(v)?.to_string());
            }
            if let Some(s) = base {
                let (mut gm, mut gk) = (Vec::new(), Vec::new());
                for (m, coord) in s.cells.keys().filter(|k| !cells.contains_key(*k)) {
                    gm.push(i64::from(m.0));
                    gk.push(serde_json::to_string(&coord.dims)?);
                }
                if !gm.is_empty() {
                    tx.execute(DELETE_CELLS_SQL, &[&mid, &gm, &gk])?;
                }
            } else {
                tx.execute(
                    "DELETE FROM improv.cell c WHERE c.model_id = $1 AND NOT EXISTS \
                 (SELECT 1 FROM unnest($2::int8[], $3::text[]) u(m, k) \
                  WHERE c.measure_id = u.m AND c.coord = u.k::jsonb)",
                    &[&mid, &ms, &coords],
                )?;
            }
            if !ms.is_empty() {
                tx.execute(UPSERT_CELLS_SQL, &[&mid, &ms, &coords, &vals])?;
            }

            Some(cells)
        };

        let new_tx: i64 = tx
            .query_one(
                "UPDATE improv.model_version SET tx = tx + 1 WHERE model_id = $1 RETURNING tx",
                &[&mid],
            )?
            .get(0);
        tx.commit()?;
        self.loaded_tx = Some(new_tx);
        if let Some(cells) = full_cells {
            self.loaded = Some(PgSnapshot::new(model, cells));
        } else if let (Some(keys), Some(s)) = (&only, &mut self.loaded) {
            s.update(model, keys, &bound_set, structure);
        }
        Ok(())
    }
}
