//! Trigger-mode planning (L1): what an input change must recompute, and
//! in-memory what-if edits.
//!
//! [`plan`] is the decision: recompute the changed inputs' [`dependents`],
//! restricted to the touched coordinates ([`Scope`]) when every measure they
//! read is element-wise (no aggregation, BY/OVER/EXCEPT projection or
//! external call), else in full.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use improv_core_model::{
    CategoryId, Coordinate, Expr, ItemId, MeasureId, MeasureKind, Model, Value,
};

use crate::{quote_ident, Error, Result, ResultRows};

/// Postgres's identifier limit (`NAMEDATALEN - 1`).
const MAX_IDENT: usize = 63;

/// The derived measures to recompute when `roots` change: the derived roots
/// themselves and every derived measure that transitively reads a root,
/// sorted by id.
// ponytail: fixpoint over all measures, O(measures × depth); build a reverse
// index if models reach thousands of measures.
pub fn dependents(model: &Model, roots: &[MeasureId]) -> Vec<MeasureId> {
    let mut hit: BTreeSet<MeasureId> = roots.iter().copied().collect();
    loop {
        let before = hit.len();
        for m in model.measures.values() {
            if let MeasureKind::Derived(f) = &m.kind {
                if !hit.contains(&m.id) && f.referenced_measures().iter().any(|r| hit.contains(r)) {
                    hit.insert(m.id);
                }
            }
        }
        if hit.len() == before {
            break;
        }
    }
    hit.into_iter()
        .filter(|id| model.measures.get(id).is_some_and(|m| !m.is_input()))
        .collect()
}

/// The coordinates a statement touched, over one relation's dimension
/// categories.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scope {
    /// The touched categories.
    pub cats: Vec<CategoryId>,
    /// Touched coordinates: one item per [`Scope::cats`] entry.
    pub keys: BTreeSet<Vec<ItemId>>,
}

impl Scope {
    /// From transition-table rows (item names in `cats` order). A row with a
    /// NULL or never-minted value is skipped: no cell can have it.
    pub fn from_rows(model: &Model, cats: &[CategoryId], rows: &[Vec<Option<String>>]) -> Scope {
        let index: HashMap<(CategoryId, &str), ItemId> = model
            .items
            .iter()
            .map(|(id, i)| ((i.category, i.name.0.as_str()), *id))
            .collect();
        let keys = rows
            .iter()
            .filter(|r| r.len() == cats.len())
            .filter_map(|r| {
                cats.iter()
                    .zip(r)
                    .map(|(c, v)| index.get(&(*c, v.as_deref()?)).copied())
                    .collect()
            })
            .collect();
        Scope {
            cats: cats.to_vec(),
            keys,
        }
    }

    /// For a measure over `cats`: `(scope index, measure position)` of each
    /// touched category it has, and the touched keys projected onto them.
    fn project(&self, cats: &[CategoryId]) -> (Vec<(usize, usize)>, HashSet<Vec<ItemId>>) {
        let shared: Vec<(usize, usize)> = self
            .cats
            .iter()
            .enumerate()
            .filter_map(|(i, c)| cats.iter().position(|m| m == c).map(|p| (i, p)))
            .collect();
        let keys = self
            .keys
            .iter()
            .filter_map(|k| shared.iter().map(|&(i, _)| k.get(i).copied()).collect())
            .collect();
        (shared, keys)
    }

    /// Drop the input cells no in-scope output cell reads: those whose
    /// projection onto the touched categories was not touched. Valid only
    /// for an element-wise [`Plan`].
    pub fn restrict_inputs(&self, model: &mut Model) {
        let projections: HashMap<MeasureId, (Vec<CategoryId>, HashSet<Vec<ItemId>>)> = model
            .measures
            .values()
            .map(|m| {
                let (shared, keys) = self.project(&m.categories);
                let cats = shared.iter().map(|&(i, _)| self.cats[i]).collect();
                (m.id, (cats, keys))
            })
            .collect();
        model.inputs.retain(|(mid, coord), _| {
            projections.get(mid).is_none_or(|(cats, keys)| {
                cats.iter()
                    .map(|c| coord.dims.get(c).copied())
                    .collect::<Option<Vec<_>>>()
                    .is_some_and(|k| keys.contains(&k))
            })
        });
    }

    /// For `measure`'s result table: the positions (in its dimension
    /// columns) of the touched categories it has, and per position the
    /// touched item names, row-aligned. `None` when it has none of them, so
    /// every row is in scope. Rows read through it ([`scoped_result_sql`])
    /// are exactly those [`Scope::retain_rows`] keeps.
    pub fn result_filter(&self, model: &Model, measure: MeasureId) -> Result<Option<ResultFilter>> {
        let m = model
            .measures
            .get(&measure)
            .ok_or_else(|| Error::Catalog(format!("unknown measure {}", measure.0)))?;
        let (shared, keys) = self.project(&m.categories);
        if shared.is_empty() {
            return Ok(None);
        }
        let name = |id: &ItemId| model.items.get(id).map(|i| i.name.0.clone());
        let tuples: BTreeSet<Vec<String>> = keys
            .iter()
            .filter_map(|k| k.iter().map(name).collect())
            .collect();
        let mut values = vec![Vec::with_capacity(tuples.len()); shared.len()];
        for t in tuples {
            for (v, x) in values.iter_mut().zip(t) {
                v.push(x);
            }
        }
        Ok(Some((shared.iter().map(|&(_, p)| p).collect(), values)))
    }

    /// Keep only `measure`'s result rows in scope.
    pub fn retain_rows(
        &self,
        model: &Model,
        measure: MeasureId,
        rows: &mut ResultRows,
    ) -> Result<()> {
        let m = model
            .measures
            .get(&measure)
            .ok_or_else(|| Error::Catalog(format!("unknown measure {}", measure.0)))?;
        let (shared, keys) = self.project(&m.categories);
        let name = |id: &ItemId| model.items.get(id).map(|i| i.name.0.as_str());
        let names: HashSet<Vec<&str>> = keys
            .iter()
            .filter_map(|k| k.iter().map(name).collect())
            .collect();
        rows.retain(|key, _| {
            shared
                .iter()
                .map(|&(_, p)| key.get(p).map(String::as_str))
                .collect::<Option<Vec<_>>>()
                .is_some_and(|k| names.contains(&k))
        });
        Ok(())
    }
}

/// [`Scope::result_filter`]: dimension positions, and per position the
/// touched names (row-aligned).
pub type ResultFilter = (Vec<usize>, Vec<Vec<String>>);

/// What a change to some input measures must recompute.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    /// Derived measures to recompute, sorted.
    pub targets: Vec<MeasureId>,
    /// `Some`: only cells in this scope can change, so inputs and results
    /// may be restricted to it. `None`: recompute the targets in full.
    pub scope: Option<Scope>,
}

/// Plan the recompute after a statement changed `changed` input measures at
/// `touched` coordinates: their [`dependents`], restricted to `touched` when
/// every measure those read is element-wise (an output cell then depends
/// only on its inputs' cells at its own coordinate, projected or
/// broadcast), else in full. Nothing touched, nothing to do.
pub fn plan(model: &Model, changed: &[MeasureId], touched: Scope) -> Plan {
    if touched.keys.is_empty() {
        return Plan {
            targets: Vec::new(),
            scope: None,
        };
    }
    Plan {
        targets: dependents(model, changed),
        scope: scopable(model, changed).then_some(touched),
    }
}

/// Whether a change to `changed` can only change cells at the touched
/// coordinates: every measure their [`dependents`] read is element-wise.
/// Then the inputs outside the touched coordinates' projections need not
/// even be loaded ([`scope_filter`]).
pub fn scopable(model: &Model, changed: &[MeasureId]) -> bool {
    model
        .measure_dependency_closure(&dependents(model, changed))
        .iter()
        .all(|id| elementwise(model, *id))
}

/// For a binding whose measure ranges over `cats`, read from dimension
/// columns `cols` (same order), restricted to the touched rows `rows`
/// (dimension values in `scope_cats` order, as [`Scope::from_rows`] takes
/// them): the columns of the touched categories it has, and per column the
/// touched values, row-aligned, each tuple once and none with a NULL. `None`
/// when it has none of the touched categories, so every row is in scope.
pub fn scope_filter(
    scope_cats: &[CategoryId],
    rows: &[Vec<Option<String>>],
    cats: &[CategoryId],
    cols: &[String],
) -> Option<(Vec<String>, Vec<Vec<String>>)> {
    let shared: Vec<(usize, &String)> = scope_cats
        .iter()
        .enumerate()
        .filter_map(|(i, c)| Some((i, cols.get(cats.iter().position(|m| m == c)?)?)))
        .collect();
    if shared.is_empty() {
        return None;
    }
    let tuples: BTreeSet<Vec<&str>> = rows
        .iter()
        .filter_map(|r| shared.iter().map(|(i, _)| r.get(*i)?.as_deref()).collect())
        .collect();
    let mut values = vec![Vec::with_capacity(tuples.len()); shared.len()];
    for t in &tuples {
        for (v, x) in values.iter_mut().zip(t) {
            v.push(x.to_string());
        }
    }
    Some((shared.into_iter().map(|(_, c)| c.clone()).collect(), values))
}

/// The most rows [`scoped_tids_sql`] lists; past it, it returns NULL.
pub const MAX_TIDS: usize = 100_000;

/// The `ctid`s of [`scoped_rel_sql`]'s rows (`rel` a plain table, without
/// inheritance children), as `tid[]` text, or NULL past 100,000 rows: one
/// scan finds the touched rows for every binding on `rel`, which then read
/// them by [`tid_rel_sql`].
pub fn scoped_tids_sql(rel: &str, cols: &[String], types: &[Option<&str>]) -> String {
    format!(
        "SELECT CASE WHEN count(*) <= {MAX_TIDS} THEN coalesce(array_agg(ctid), '{{}}')::text END \
         FROM {rel} WHERE {}",
        scope_where(cols, types)
    )
}

/// Whether a dimension column of type `typname` compares as itself in a
/// scope filter ([`scoped_rel_sql`]): its `::text` read back as the type is
/// equal to it, so the filter can use the column's own equality (and an
/// index on it). Not for floats (their text depends on
/// `extra_float_digits`) nor dates and timestamps (on `DateStyle`).
pub fn native_scope_type(typname: &str) -> bool {
    matches!(
        typname,
        "int2" | "int4" | "int8" | "text" | "varchar" | "bpchar" | "bool" | "numeric" | "uuid"
    )
}

/// Relation `rel` restricted to the rows whose `ctid` is in `$1::tid[]` (a
/// TID scan): [`scoped_tids_sql`]'s rows, as `select_bound_sql`'s `rel`.
/// Read under the same snapshot as [`scoped_tids_sql`] (one trigger call's
/// active snapshot), a `ctid` still names the row version that query saw.
pub fn tid_rel_sql(rel: &str) -> String {
    format!("(SELECT * FROM {rel} WHERE ctid = ANY($1::text::tid[])) improv_scope")
}

/// `select_result_sql` restricted to the rows whose dimension columns at
/// `positions` are one of the tuples passed as `$1::text[]`, … (one array
/// per position, row-aligned): the in-scope rows of a result table
/// ([`Scope::result_filter`]), through its primary key.
pub fn scoped_result_sql(
    table: &str,
    dim_cols: &[String],
    vt: improv_core_model::ValueType,
    positions: &[usize],
) -> Result<String> {
    let lhs: Vec<String> = positions
        .iter()
        .map(|&p| {
            dim_cols
                .get(p)
                .map(|c| quote_ident(c))
                .ok_or_else(|| Error::Catalog(format!("no dimension column {p}")))
        })
        .collect::<Result<_>>()?;
    let arrays: Vec<String> = (1..=lhs.len()).map(|i| format!("${i}::text[]")).collect();
    Ok(format!(
        "{} WHERE ({}) IN (SELECT * FROM unnest({}))",
        crate::select_result_sql(table, dim_cols, vt)?,
        lhs.join(", "),
        arrays.join(", ")
    ))
}

/// Relation `rel` (already quoted) restricted to the rows whose `cols` are
/// one of the tuples passed, as text, in `$1::text[]`, `$2::text[]`, … (one
/// array per column, row-aligned): a subquery to read a binding through
/// (`select_bound_sql`'s `rel`) so an aggregated binding loads only the
/// touched coordinates' groups. A column whose type is in `types` (by
/// position, `None` for text) and [`native_scope_type`] compares as that
/// type, so an index on it serves the filter; the values then may match
/// more rows than their text (`1.50` and `1.5`), which the caller drops
/// ([`Scope::restrict_inputs`]).
pub fn scoped_rel_sql(rel: &str, cols: &[String], types: &[Option<&str>]) -> String {
    format!(
        "(SELECT * FROM {rel} WHERE {}) improv_scope",
        scope_where(cols, types)
    )
}

/// [`scoped_rel_sql`]'s condition.
fn scope_where(cols: &[String], types: &[Option<&str>]) -> String {
    let native = |i: usize| {
        types
            .get(i)
            .copied()
            .flatten()
            .filter(|t| native_scope_type(t))
    };
    let lhs: Vec<String> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| match native(i) {
            Some(_) => quote_ident(c),
            None => format!("{}::text", quote_ident(c)),
        })
        .collect();
    let arrays: Vec<String> = (1..=cols.len())
        .map(|i| match native(i - 1) {
            Some(t) => format!("${i}::text[]::{}[]", quote_ident(t)),
            None => format!("${i}::text[]"),
        })
        .collect();
    format!(
        "({}) IN (SELECT * FROM unnest({}))",
        lhs.join(", "),
        arrays.join(", ")
    )
}

/// An input, or a formula of operators and scalar functions over plain
/// references to measures whose categories are all `id`'s own.
fn elementwise(model: &Model, id: MeasureId) -> bool {
    if model.external_calls.contains_key(&id) {
        return false;
    }
    match model.measures.get(&id).map(|m| (&m.kind, &m.categories)) {
        Some((MeasureKind::Input, _)) => true,
        Some((MeasureKind::Derived(f), cats)) => expr_elementwise(model, cats, &f.expr),
        None => false,
    }
}

fn expr_elementwise(model: &Model, cats: &[CategoryId], e: &Expr) -> bool {
    match e {
        Expr::Literal(_) | Expr::Category(_) => true,
        Expr::Ref(r, spec) => {
            spec.by.is_empty()
                && spec.over.is_empty()
                && spec.except.is_empty()
                && model
                    .measures
                    .get(r)
                    .is_some_and(|m| m.categories.iter().all(|c| cats.contains(c)))
        }
        Expr::UnaryOp(_, a) => expr_elementwise(model, cats, a),
        Expr::BinaryOp(_, a, b) => {
            expr_elementwise(model, cats, a) && expr_elementwise(model, cats, b)
        }
        // Scalar and lazy (IF-family) calls read only their own coordinate;
        // the dimensional ones (PREV, POSITION) read other items.
        // A named LAMBDA reads only its arguments: element-wise iff its
        // expansion is.
        Expr::Call(f, _) if improv_core_model::functions::named_lambda_of(*f).is_some() => model
            .expand_lambdas(e)
            .is_ok_and(|x| expr_elementwise(model, cats, &x)),
        Expr::Call(f, args) => {
            improv_core_model::functions::by_id(*f).is_some_and(|d| {
                !d.kind.reduces()
                    && d.category != improv_core_model::functions::Category::Dimensional
            }) && args.iter().all(|a| expr_elementwise(model, cats, a))
        }
    }
}

/// Measure ids by name (case-insensitive), in order.
pub fn measure_ids(model: &Model, names: &[String]) -> Result<Vec<MeasureId>> {
    names
        .iter()
        .map(|n| {
            find_measure(model, n).ok_or_else(|| Error::Catalog(format!("unknown measure {n:?}")))
        })
        .collect()
}

fn find_measure(model: &Model, name: &str) -> Option<MeasureId> {
    model
        .measures
        .values()
        .find(|m| m.name.0.eq_ignore_ascii_case(name))
        .map(|m| m.id)
}

/// One touched row's dimension values (item names), in some category order.
pub type DimRow = Vec<Option<String>>;

/// One what-if edit: an input measure, a coordinate, and its new value
/// (`None` removes the cell).
pub type Edit = (MeasureId, Coordinate, Option<Value>);

/// Apply what-if `edits` to `model`'s input cells in memory and return the
/// edited measures ([`parse_edits`], then [`set_edits`]).
pub fn apply_edits(model: &mut Model, edits: &str) -> Result<Vec<MeasureId>> {
    let edits = parse_edits(model, edits)?;
    Ok(set_edits(model, &edits))
}

/// Set `edits` on `model`'s input cells; returns the edited measures, sorted.
pub fn set_edits(model: &mut Model, edits: &[Edit]) -> Vec<MeasureId> {
    for (id, coord, v) in edits {
        match v {
            None => {
                model.inputs.remove(&(*id, coord.clone()));
            }
            Some(v) => model.set_input(*id, coord.clone(), v.clone()),
        }
    }
    let ids: BTreeSet<MeasureId> = edits.iter().map(|(id, _, _)| *id).collect();
    ids.into_iter().collect()
}

/// The coordinates `edits` touch, as [`Scope::from_rows`] and
/// [`scope_filter`] take them: the edited measures' categories and one row
/// of item names per edit. `None` unless every edited measure has the same
/// categories (or there are no edits).
pub fn edit_rows(model: &Model, edits: &[Edit]) -> Option<(Vec<CategoryId>, Vec<DimRow>)> {
    let cats = model.measures.get(&edits.first()?.0)?.categories.clone();
    let mut rows = Vec::with_capacity(edits.len());
    for (id, coord, _) in edits {
        let m = model.measures.get(id)?;
        if m.categories.len() != cats.len() || !m.categories.iter().all(|c| cats.contains(c)) {
            return None;
        }
        let name = |c: &CategoryId| {
            let item = coord.dims.get(c)?;
            Some(model.items.get(item)?.name.0.clone())
        };
        rows.push(cats.iter().map(name).collect());
    }
    Some((cats, rows))
}

/// Parse what-if `edits` against `model`: a JSON array of `{"measure": name,
/// "coord": {category: item}, "value": v | null}`, `v` a number, a bool, a
/// string, or a datetime as an RFC 3339 string, by the measure's type
/// (measure and category names case-insensitive; `null` removes the cell).
pub fn parse_edits(model: &Model, edits: &str) -> Result<Vec<Edit>> {
    use serde_json::Value as J;
    let bad = |what: String| Error::Catalog(format!("what_if edit: {what}"));
    let json: J = serde_json::from_str(edits).map_err(|e| bad(e.to_string()))?;
    let list = json
        .as_array()
        .ok_or_else(|| bad("edits must be a JSON array".into()))?;
    let mut out = Vec::with_capacity(list.len());
    for e in list {
        let name = e
            .get("measure")
            .and_then(J::as_str)
            .ok_or_else(|| bad(format!("{e} has no \"measure\" name")))?;
        let id =
            find_measure(model, name).ok_or_else(|| bad(format!("unknown measure {name:?}")))?;
        let m = &model.measures[&id];
        if !m.is_input() {
            return Err(bad(format!("{name} is not an input measure")));
        }
        let vt = m.value_type;
        let want: BTreeSet<CategoryId> = m.categories.iter().copied().collect();
        let coord = e
            .get("coord")
            .and_then(J::as_object)
            .ok_or_else(|| bad(format!("{e} has no \"coord\" object")))?;
        let mut dims = BTreeMap::new();
        for (cat_name, item) in coord {
            let (cat, _) = model
                .categories
                .iter()
                .find(|(_, c)| c.name.0.eq_ignore_ascii_case(cat_name))
                .ok_or_else(|| bad(format!("unknown category {cat_name:?}")))?;
            let item = item
                .as_str()
                .ok_or_else(|| bad(format!("{item} is not an item name")))?;
            let (it, _) = model
                .items
                .iter()
                .find(|(_, i)| i.category == *cat && i.name.0 == item)
                .ok_or_else(|| bad(format!("{cat_name} has no item {item:?}")))?;
            dims.insert(*cat, *it);
        }
        if !dims.keys().eq(want.iter()) {
            return Err(bad(format!("coord must name exactly {name}'s categories")));
        }
        let coord = Coordinate { dims };
        let v = match e.get("value") {
            Some(J::Null) => None,
            v => Some(v.and_then(|v| crate::json_value(vt, v)).ok_or_else(|| {
                bad(format!(
                    "{e} needs a {} or null \"value\"",
                    crate::value_type_name(vt)
                ))
            })?),
        };
        out.push((id, coord, v));
    }
    Ok(out)
}

/// The cells of `new` that differ from `old` (`Some`), and the cells of
/// `old` that `new` lacks (`None`), in key order.
pub fn cell_changes(
    old: &ResultRows,
    new: &ResultRows,
) -> Vec<(Vec<String>, Option<improv_engine::CellValue>)> {
    let mut out: Vec<_> = new
        .iter()
        .filter(|(k, v)| old.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), Some(v.clone())))
        .collect();
    out.extend(
        old.keys()
            .filter(|k| !new.contains_key(*k))
            .map(|k| (k.clone(), None)),
    );
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// A result key (item names in `measure`'s category order) as
/// `{"<category>": "<item>"}`.
pub fn coord_json(model: &Model, measure: MeasureId, key: &[String]) -> Result<serde_json::Value> {
    let m = model
        .measures
        .get(&measure)
        .ok_or_else(|| Error::Catalog(format!("unknown measure {}", measure.0)))?;
    let mut obj = serde_json::Map::new();
    for (c, item) in m.categories.iter().zip(key) {
        let cat = model
            .categories
            .get(c)
            .ok_or_else(|| Error::Catalog(format!("unknown category {}", c.0)))?;
        obj.insert(cat.name.0.clone(), item.clone().into());
    }
    Ok(obj.into())
}

/// A result value as JSON: a number (`"NaN"`, `"Infinity"` or `"-Infinity"`
/// when not finite, as `float8` prints them), a bool, a string, or a
/// datetime as an RFC 3339 string. An error is `null`.
pub fn value_json(v: &improv_engine::CellValue) -> serde_json::Value {
    use improv_engine::CellValue as C;
    use serde_json::Value as J;
    match v {
        C::Num(_) => {
            let n = v.as_num().unwrap_or(f64::NAN);
            // Whole numbers print as float8 does (`7`, not serde's `7.0`).
            if n.fract() == 0.0 && n.abs() < 2f64.powi(53) {
                return J::from(n as i64);
            }
            serde_json::Number::from_f64(n).map_or_else(
                || {
                    J::from(match n {
                        f64::INFINITY => "Infinity",
                        f64::NEG_INFINITY => "-Infinity",
                        _ => "NaN",
                    })
                },
                J::Number,
            )
        }
        C::Bool(b) => J::Bool(*b),
        C::Text(t) => J::from(t.as_str()),
        C::Date(_) => J::from(v.to_string()),
        C::Err(_) => J::Null,
    }
}

/// The sync trigger for `op` (`ins` / `upd` / `del`):
/// `improv_<lower(model)>_sync_<op>`, which must fit an identifier.
pub fn sync_trigger_name(model: &str, op: &str) -> Result<String> {
    let name = format!("improv_{}_sync_{op}", model.to_ascii_lowercase());
    if name.len() > MAX_IDENT {
        return Err(Error::Catalog(format!(
            "model name {model:?} is too long for trigger mode (at most {} bytes)",
            MAX_IDENT + model.len() - name.len()
        )));
    }
    Ok(name)
}

/// The logical replication slot (and publication) syncing `model`:
/// `improv_<lower(model)>`, within Postgres' 63-byte name limit.
pub fn slot_name(model: &str) -> Result<String> {
    let name = format!("improv_{}", model.to_ascii_lowercase());
    if name.len() > MAX_IDENT {
        return Err(Error::Catalog(format!(
            "model name {model:?} is too long for logical mode (at most {} bytes)",
            MAX_IDENT + model.len() - name.len()
        )));
    }
    Ok(name)
}

/// A SQL string literal, as Postgres's `quote_literal()` writes it: a
/// backslash makes it an `E'...'` literal with the backslashes doubled, so
/// it reads the same whatever `standard_conforming_strings` is.
pub fn quote_literal(s: &str) -> String {
    let q = s.replace('\'', "''");
    if s.contains('\\') {
        format!("E'{}'", q.replace('\\', "\\\\"))
    } else {
        format!("'{q}'")
    }
}

/// `SELECT` of the distinct dimension values (as text) in a statement's
/// transition tables, given the names of those present; `None` when there
/// is nothing to read.
pub fn touched_sql(old: Option<&str>, new: Option<&str>, cols: &[String]) -> Option<String> {
    if cols.is_empty() {
        return None;
    }
    let dims: Vec<String> = cols
        .iter()
        .map(|c| format!("{}::text", quote_ident(c)))
        .collect();
    let parts: Vec<String> = [old, new]
        .into_iter()
        .flatten()
        .map(|t| format!("SELECT {} FROM {}", dims.join(", "), quote_ident(t)))
        .collect();
    (!parts.is_empty()).then(|| parts.join(" UNION "))
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use crate::{build_model, define, result_rows, Catalog, CategoryRow, ItemRow, MeasureRow};
    use improv_core_model::{Value, ValueType};
    use improv_engine::dataflow::evaluate;
    use improv_engine::CellValue;

    const PRICE: MeasureId = MeasureId(1);
    const QTY: MeasureId = MeasureId(2);
    const COST: MeasureId = MeasureId(3);
    const T: CategoryId = CategoryId(1);
    const P: CategoryId = CategoryId(2);
    const ALL: [&str; 4] = [
        "Revenue = Price * Quantity",
        "Total = SUM(Revenue OVER Time)",
        "Margin = Price - Cost",
        "Overhead = Cost * 2",
    ];

    fn input(id: u32, name: &str, cats: &[u32]) -> MeasureRow {
        MeasureRow {
            id,
            name: name.into(),
            value_type: "number".into(),
            kind: "input".into(),
            formula: None,
            description: None,
            categories: cats.to_vec(),
        }
    }

    fn coord(pairs: &[(u32, u32)]) -> Coordinate {
        Coordinate::from_pairs(pairs.iter().map(|&(c, i)| (CategoryId(c), ItemId(i))))
    }

    /// Price, Quantity [Time, Product] and Cost [Product] over
    /// {Q1, Q2} × {Widget, Gadget} (items 1..4), every input cell set, plus
    /// `defs` as measures 10, 11, ...
    fn model(defs: &[&str]) -> Model {
        model_with(&[], defs)
    }

    /// [`model`] with named LAMBDAs `lambdas` (ids 1, 2, ...) defined first.
    fn model_with(lambdas: &[&str], defs: &[&str]) -> Model {
        let mut cat = Catalog::default();
        cat.categories.extend([
            CategoryRow {
                id: 1,
                name: "Time".into(),
            },
            CategoryRow {
                id: 2,
                name: "Product".into(),
            },
        ]);
        cat.items.extend(
            [
                (1, 1, "Q1"),
                (2, 1, "Q2"),
                (3, 2, "Widget"),
                (4, 2, "Gadget"),
            ]
            .map(|(id, category_id, n)| ItemRow {
                id,
                category_id,
                name: n.into(),
            }),
        );
        cat.measures.extend([
            input(1, "Price", &[1, 2]),
            input(2, "Quantity", &[1, 2]),
            input(3, "Cost", &[2]),
        ]);
        for (id, l) in (1..).zip(lambdas) {
            cat.lambdas.push(crate::LambdaRow {
                id,
                name: l.split('=').next().unwrap().trim().into(),
                definition: l.to_string(),
            });
        }
        for (id, d) in (10..).zip(defs) {
            let row = define(&build_model(&cat).unwrap(), d, id).unwrap();
            cat.measures.push(row);
        }
        let mut m = build_model(&cat).unwrap();
        for p in [3, 4] {
            m.set_input(COST, coord(&[(2, p)]), Value::Number(f64::from(p)));
            for t in [1, 2] {
                let c = coord(&[(1, t), (2, p)]);
                m.set_input(PRICE, c.clone(), Value::Number(f64::from(10 * p)));
                m.set_input(QTY, c, Value::Number(f64::from(100 * t + p)));
            }
        }
        m
    }

    fn ids(v: &[u32]) -> Vec<MeasureId> {
        v.iter().map(|&i| MeasureId(i)).collect()
    }

    fn touched(m: &Model, cats: &[CategoryId], rows: &[&[Option<&str>]]) -> Scope {
        let rows: Vec<Vec<Option<String>>> = rows
            .iter()
            .map(|r| r.iter().map(|v| v.map(String::from)).collect())
            .collect();
        Scope::from_rows(m, cats, &rows)
    }

    #[test]
    fn dependents_follow_formulas_transitively() {
        let m = model(&ALL);
        assert_eq!(dependents(&m, &[PRICE]), ids(&[10, 11, 12]));
        assert_eq!(dependents(&m, &[QTY]), ids(&[10, 11]));
        assert_eq!(dependents(&m, &[COST]), ids(&[12, 13]));
        assert_eq!(
            dependents(&m, &[MeasureId(10)]),
            ids(&[10, 11]),
            "a derived root too"
        );
        assert!(dependents(&m, &[]).is_empty());
    }

    #[test]
    fn plan_restricts_only_element_wise_chains() {
        let m = model(&ALL);
        let s = touched(&m, &[T, P], &[&[Some("Q1"), Some("Widget")]]);
        // Cost feeds Margin (broadcast, larger operand left) and Overhead.
        let p = plan(&m, &[COST], s.clone());
        assert_eq!(p.targets, ids(&[12, 13]));
        assert_eq!(p.scope.as_ref(), Some(&s));
        // Price also feeds Total, an aggregation: recompute in full.
        let p = plan(&m, &[PRICE], s.clone());
        assert_eq!(p.targets, ids(&[10, 11, 12]));
        assert_eq!(p.scope, None);
        // A derived measure reading Total is not element-wise either.
        let m2 = model(&[
            "Revenue = Price * Quantity",
            "Total = SUM(Revenue OVER Time)",
            "Share = Total * 2",
        ]);
        assert_eq!(plan(&m2, &[MeasureId(11)], s.clone()).scope, None);
        // Scalar functions are element-wise.
        let m3 = model(&["Spread = ABS(Price - Cost)", "Neg = -Spread"]);
        assert_eq!(plan(&m3, &[PRICE], s.clone()).scope, Some(s.clone()));
        // Nothing touched: nothing to do.
        let p = plan(&m, &[PRICE], Scope::default());
        assert!(p.targets.is_empty());
        // A projected reference (BY/OVER/EXCEPT) or an external call is not
        // element-wise, wherever it sits in the expression.
        let m4 = model(&["Spread = Price - Cost", "Neg = -Spread"]);
        for spec in [
            improv_core_model::DimensionSpec {
                by: vec![T],
                ..Default::default()
            },
            improv_core_model::DimensionSpec {
                over: vec![T],
                ..Default::default()
            },
            improv_core_model::DimensionSpec {
                except: vec![T],
                ..Default::default()
            },
        ] {
            let mut m = m4.clone();
            let MeasureKind::Derived(f) = &mut m.measures.get_mut(&MeasureId(10)).unwrap().kind
            else {
                unreachable!()
            };
            f.expr = Expr::BinaryOp(
                improv_core_model::BinaryOp::Sub,
                Box::new(Expr::Ref(PRICE, Default::default())),
                Box::new(Expr::Ref(COST, spec)),
            );
            assert_eq!(plan(&m, &[PRICE], s.clone()).scope, None);
        }
        let mut m = m4.clone();
        m.external_calls.insert(
            MeasureId(11),
            improv_core_model::ExternalCall {
                func: "f".into(),
                arg_measures: vec![MeasureId(10)],
                refresh_policy: Default::default(),
            },
        );
        assert_eq!(plan(&m, &[PRICE], s.clone()).scope, None);
        // A named LAMBDA is element-wise when its body is.
        let lambdas = [
            "Twice = LAMBDA(x, x * 2)",
            "Top = LAMBDA(x, c, MAX(x OVER c))",
        ];
        let m = model_with(
            &lambdas,
            &["D = Twice(Price)", "Share = Price / Top(Price, Time)"],
        );
        assert!(scopable(&m, &[MeasureId(10)]));
        assert!(!scopable(&m, &[MeasureId(11)]));
        // One it cannot expand (gone from the model) is not.
        let mut gone = m.clone();
        gone.lambdas.clear();
        assert!(!scopable(&gone, &[MeasureId(10)]));
        // An aggregation on either side of an operator is not.
        let m = model(&["Left = SUM(Price OVER Time) + Cost"]);
        assert!(!scopable(&m, &[COST]));
        // Nor is a measure the model does not have, or a reference to one.
        let mut m = model(&["Spread = Price - Cost"]);
        m.measures.remove(&COST);
        assert!(!elementwise(&m, COST));
        assert!(!elementwise(&m, MeasureId(10)));
    }

    #[test]
    fn scope_filters_restrict_bindings_to_the_touched_tuples() {
        let rows = vec![
            vec![Some("Q1".to_string()), Some("Widget".to_string())],
            vec![Some("Q1".into()), Some("Widget".into())],
            vec![Some("Q2".into()), None],
            vec![Some("Q2".into()), Some("Gadget".into())],
        ];
        let cols = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        // A binding over both: the distinct non-NULL tuples, row-aligned.
        assert_eq!(
            scope_filter(&[T, P], &rows, &[T, P], &cols(&["quarter", "product"])),
            Some((
                cols(&["quarter", "product"]),
                vec![cols(&["Q1", "Q2"]), cols(&["Widget", "Gadget"])]
            ))
        );
        // Over Product only, its column under its own name.
        assert_eq!(
            scope_filter(&[T, P], &rows, &[P], &cols(&["item"])),
            Some((cols(&["item"]), vec![cols(&["Gadget", "Widget"])]))
        );
        // Over neither: every row.
        assert_eq!(scope_filter(&[T], &rows, &[P], &cols(&["product"])), None);
        assert_eq!(
            scoped_rel_sql("public.sales", &cols(&["quarter", "product"]), &[]),
            "(SELECT * FROM public.sales WHERE (\"quarter\"::text, \"product\"::text) \
             IN (SELECT * FROM unnest($1::text[], $2::text[]))) improv_scope"
        );
        // An int and a text column compare natively; a float as text.
        assert_eq!(
            scoped_rel_sql(
                "s",
                &cols(&["y", "p", "f"]),
                &[Some("int4"), Some("text"), Some("float8")]
            ),
            "(SELECT * FROM s WHERE (\"y\", \"p\", \"f\"::text) IN (SELECT * FROM \
             unnest($1::text[]::\"int4\"[], $2::text[]::\"text\"[], $3::text[]))) improv_scope"
        );
        assert!(native_scope_type("uuid") && !native_scope_type("date"));
    }

    #[test]
    fn scope_skips_null_unknown_and_short_rows() {
        let m = model(&[]);
        let s = touched(
            &m,
            &[T, P],
            &[
                &[Some("Q1"), Some("Widget")],
                &[None, Some("Gadget")],
                &[Some("Q9"), Some("Widget")],
                &[Some("Q1")],
            ],
        );
        assert_eq!(s.keys, BTreeSet::from([vec![ItemId(1), ItemId(3)]]));
    }

    #[test]
    fn retain_rows_projects_the_scope() {
        let m = model(&[]);
        let all: ResultRows = [
            ("Q1", "Widget"),
            ("Q1", "Gadget"),
            ("Q2", "Widget"),
            ("Q2", "Gadget"),
        ]
        .into_iter()
        .map(|(t, p)| (vec![t.to_string(), p.to_string()], CellValue::num(1.0)))
        .collect();
        let kept = |s: Scope| {
            let mut rows = all.clone();
            s.retain_rows(&m, PRICE, &mut rows).unwrap();
            rows.keys().map(|k| k.join("/")).collect::<Vec<_>>()
        };
        assert_eq!(
            kept(touched(&m, &[P], &[&[Some("Widget")]])),
            ["Q1/Widget", "Q2/Widget"]
        );
        assert_eq!(
            kept(touched(&m, &[T, P], &[&[Some("Q2"), Some("Gadget")]])),
            ["Q2/Gadget"]
        );
        let mut rows = all.clone();
        assert!(Scope::default()
            .retain_rows(&m, MeasureId(99), &mut rows)
            .is_err());
        // The SQL filter keeps the same rows: Widget at position 1.
        let s = touched(&m, &[P], &[&[Some("Widget")], &[Some("Widget")]]);
        assert_eq!(
            s.result_filter(&m, PRICE).unwrap(),
            Some((vec![1], vec![vec!["Widget".to_string()]]))
        );
        let s = touched(&m, &[T, P], &[&[Some("Q2"), Some("Gadget")]]);
        assert_eq!(
            s.result_filter(&m, PRICE).unwrap(),
            Some((vec![0, 1], vec![vec!["Q2".into()], vec!["Gadget".into()]]))
        );
        assert!(s.result_filter(&m, MeasureId(99)).is_err());
        // A measure with none of the touched categories: every row.
        let mut m2 = m.clone();
        m2.measures.get_mut(&PRICE).unwrap().categories = vec![];
        assert_eq!(s.result_filter(&m2, PRICE).unwrap(), None);
        let cols = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            scoped_result_sql("r", &cols(&["time", "product"]), ValueType::Number, &[1]).unwrap(),
            "SELECT \"time\", \"product\", value::float8 FROM r WHERE (\"product\") \
             IN (SELECT * FROM unnest($1::text[]))"
        );
        assert!(scoped_result_sql("r", &cols(&["time"]), ValueType::Number, &[1]).is_err());
        assert_eq!(
            scoped_tids_sql("s", &cols(&["a"]), &[None]),
            "SELECT CASE WHEN count(*) <= 100000 THEN coalesce(array_agg(ctid), '{}')::text END \
             FROM s WHERE (\"a\"::text) IN (SELECT * FROM unnest($1::text[]))"
        );
        assert_eq!(
            tid_rel_sql("s"),
            "(SELECT * FROM s WHERE ctid = ANY($1::text::tid[])) improv_scope"
        );
    }

    #[test]
    fn restricted_inputs_compute_the_in_scope_cells() {
        let mut full_model = model(&[
            "Revenue = Price * Quantity",
            "Margin = Price - Cost",
            "Net = Revenue - Cost",
            // Cost has no Time: each branch supplies its own cells.
            "Pick = IF(Cost > 3, Revenue, Margin)",
            "Flip = IF(Cost > 3, Margin, COALESCE(Quantity, Price))",
        ]);
        // A gap in one branch only.
        full_model.inputs.remove(&(QTY, coord(&[(1, 1), (2, 3)])));
        let targets = ids(&[10, 11, 12, 13, 14]);
        let full = evaluate(&full_model, &targets).unwrap();
        for s in [
            touched(&full_model, &[T, P], &[&[Some("Q2"), Some("Gadget")]]),
            touched(&full_model, &[P], &[&[Some("Widget")]]),
        ] {
            let mut m = full_model.clone();
            s.restrict_inputs(&mut m);
            assert!(m.inputs.len() < full_model.inputs.len());
            let part = evaluate(&m, &targets).unwrap();
            for t in &targets {
                let mut want = result_rows(&full_model, *t, &full[t]).unwrap();
                s.retain_rows(&full_model, *t, &mut want).unwrap();
                let mut got = result_rows(&m, *t, &part[t]).unwrap();
                s.retain_rows(&m, *t, &mut got).unwrap();
                assert!(!want.is_empty());
                assert_eq!(got, want, "measure {t:?}");
            }
        }
    }

    #[test]
    fn edits_set_and_clear_input_cells() {
        let mut m = model(&["Revenue = Price * Quantity"]);
        let changed = apply_edits(
            &mut m,
            r#"[{"measure": "price", "coord": {"Time": "Q1", "product": "Widget"}, "value": 11},
                {"measure": "Cost", "coord": {"Product": "Gadget"}, "value": null}]"#,
        )
        .unwrap();
        assert_eq!(changed, vec![PRICE, COST]);
        assert_eq!(
            m.input(PRICE, &coord(&[(1, 1), (2, 3)])),
            Some(&Value::Number(11.0))
        );
        assert_eq!(m.input(COST, &coord(&[(2, 4)])), None);
        // A typed input takes a value of its type.
        let at = |vt, json: &str| {
            let mut m = m.clone();
            m.measures.get_mut(&COST).unwrap().value_type = vt;
            let edit = format!(
                r#"[{{"measure": "Cost", "coord": {{"Product": "Widget"}}, "value": {json}}}]"#
            );
            apply_edits(&mut m, &edit).map(|_| m.input(COST, &coord(&[(2, 3)])).cloned())
        };
        assert_eq!(
            at(ValueType::Text, r#""x""#).unwrap(),
            Some(Value::Text("x".into()))
        );
        assert_eq!(
            at(ValueType::Boolean, "true").unwrap(),
            Some(Value::Boolean(true))
        );
        let day = chrono::DateTime::from_timestamp_millis(86_400_000).unwrap();
        assert_eq!(
            at(ValueType::DateTime, r#""1970-01-02T01:00:00+01:00""#).unwrap(),
            Some(Value::DateTime(day))
        );
        let e = at(ValueType::Boolean, "1").unwrap_err().to_string();
        assert!(e.contains("needs a boolean or null"), "{e}");
        for (edits, err) in [
            ("{", "what_if edit"),
            ("{}", "array"),
            (r#"[{"coord": {}}]"#, "\"measure\""),
            (r#"[{"measure": "Nope"}]"#, "unknown measure"),
            (r#"[{"measure": "Revenue"}]"#, "not an input"),
            (r#"[{"measure": "Cost", "value": 1}]"#, "\"coord\""),
            (
                r#"[{"measure": "Cost", "coord": {"Shape": "Round"}}]"#,
                "unknown category",
            ),
            (
                r#"[{"measure": "Cost", "coord": {"Product": 3}}]"#,
                "not an item name",
            ),
            (
                r#"[{"measure": "Cost", "coord": {"Product": "Nope"}}]"#,
                "no item",
            ),
            (
                r#"[{"measure": "Cost", "coord": {"Time": "Q1"}}]"#,
                "exactly",
            ),
            (
                r#"[{"measure": "Cost", "coord": {"Product": "Widget"}, "value": "x"}]"#,
                "value",
            ),
            (
                r#"[{"measure": "Cost", "coord": {"Product": "Widget"}}]"#,
                "value",
            ),
        ] {
            let e = apply_edits(&mut m.clone(), edits).unwrap_err().to_string();
            assert!(e.contains(err), "{edits}: {e}");
        }
    }

    /// `edit_rows` names each edit's coordinate in the first edit's category
    /// order, or gives up on mixed category sets; `set_edits` sets and
    /// clears the cells.
    #[test]
    fn edit_rows_and_set_edits() {
        let m = model(&[]);
        let e = parse_edits(
            &m,
            r#"[{"measure": "Cost", "coord": {"Product": "Gadget"}, "value": 6},
                {"measure": "Cost", "coord": {"Product": "Widget"}, "value": null}]"#,
        )
        .unwrap();
        assert_eq!(
            edit_rows(&m, &e),
            Some((
                vec![P],
                vec![vec![Some("Gadget".into())], vec![Some("Widget".into())]]
            ))
        );
        let mut m2 = m.clone();
        assert_eq!(set_edits(&mut m2, &e), vec![COST]);
        assert_eq!(m2.input(COST, &coord(&[(2, 4)])), Some(&Value::Number(6.0)));
        assert_eq!(m2.input(COST, &coord(&[(2, 3)])), None);
        let mixed = parse_edits(
            &m,
            r#"[{"measure": "Cost", "coord": {"Product": "Gadget"}, "value": 6},
                {"measure": "Price", "coord": {"Time": "Q1", "Product": "Gadget"}, "value": 1}]"#,
        )
        .unwrap();
        assert_eq!(edit_rows(&m, &mixed), None);
        // As many categories, but other ones.
        let mut other = m.clone();
        other.measures.get_mut(&PRICE).unwrap().categories = vec![T];
        let swapped = vec![e[0].clone(), (PRICE, coord(&[(1, 1)]), None)];
        assert_eq!(edit_rows(&other, &swapped), None);
        assert_eq!(edit_rows(&m, &[]), None);
        // An unknown item or measure: no name, or no rows.
        let ghost = vec![(COST, coord(&[(2, 99)]), None)];
        assert_eq!(edit_rows(&m, &ghost), Some((vec![P], vec![vec![None]])));
        assert_eq!(edit_rows(&m, &[(MeasureId(77), coord(&[]), None)]), None);
        let tail = vec![e[0].clone(), (MeasureId(77), coord(&[]), None)];
        assert_eq!(edit_rows(&m, &tail), None);
    }

    #[test]
    fn changes_and_coord_json() {
        let rows = |v: &[(&str, f64)]| -> ResultRows {
            v.iter()
                .map(|(k, x)| (vec![k.to_string()], CellValue::num(*x)))
                .collect()
        };
        let old = rows(&[("a", 1.0), ("b", 2.0), ("c", 3.0)]);
        let new = rows(&[("a", 1.0), ("b", 5.0), ("d", 4.0)]);
        assert_eq!(
            cell_changes(&old, &new),
            vec![
                (vec!["b".to_string()], Some(CellValue::num(5.0))),
                (vec!["c".to_string()], None),
                (vec!["d".to_string()], Some(CellValue::num(4.0))),
            ]
        );
        let m = model(&[]);
        assert_eq!(
            coord_json(&m, PRICE, &["Q1".into(), "Widget".into()]).unwrap(),
            serde_json::json!({"Time": "Q1", "Product": "Widget"})
        );
        assert!(coord_json(&m, MeasureId(99), &[]).is_err());
        let mut no_time = m.clone();
        no_time.categories.remove(&T);
        let e = coord_json(&no_time, PRICE, &["Q1".into(), "Widget".into()]).unwrap_err();
        assert_eq!(e.to_string(), "catalog: unknown category 1");
    }

    #[test]
    fn values_as_json() {
        use improv_engine::CellValue as C;
        use serde_json::json;
        for (v, want) in [
            (C::num(1.5), json!(1.5)),
            (C::num(7.0), json!(7)),
            (C::num(1e300), json!(1e300)),
            (C::num(f64::NAN), json!("NaN")),
            (C::num(f64::INFINITY), json!("Infinity")),
            (C::num(f64::NEG_INFINITY), json!("-Infinity")),
            (C::Bool(true), json!(true)),
            (C::Text("a".into()), json!("a")),
            (C::Date(86_400_000), json!("1970-01-02T00:00:00+00:00")),
            (C::Err(0), json!(null)),
        ] {
            assert_eq!(value_json(&v), want, "{v:?}");
        }
    }

    #[test]
    fn names_and_sql() {
        assert_eq!(
            sync_trigger_name("Plan", "upd").unwrap(),
            "improv_plan_sync_upd"
        );
        assert!(sync_trigger_name(&"m".repeat(47), "ins").is_ok());
        let e = sync_trigger_name(&"m".repeat(48), "ins").unwrap_err();
        assert!(e.to_string().contains("at most 47 bytes"), "{e}");
        assert_eq!(quote_literal("it's"), "'it''s'");
        assert_eq!(quote_literal(r"a\'b"), r"E'a\\''b'");
        let cols = ["quarter".to_string(), "pro\"duct".to_string()];
        assert_eq!(
            touched_sql(Some("improv_old"), Some("improv_new"), &cols).unwrap(),
            "SELECT \"quarter\"::text, \"pro\"\"duct\"::text FROM \"improv_old\" UNION \
             SELECT \"quarter\"::text, \"pro\"\"duct\"::text FROM \"improv_new\""
        );
        assert_eq!(
            touched_sql(None, Some("n"), &cols[..1]).unwrap(),
            "SELECT \"quarter\"::text FROM \"n\""
        );
        assert_eq!(touched_sql(None, None, &cols), None);
        assert_eq!(touched_sql(Some("o"), None, &[]), None);
        let m = model(&[]);
        assert_eq!(
            measure_ids(&m, &["COST".into(), "price".into()]).unwrap(),
            vec![COST, PRICE]
        );
        assert!(measure_ids(&m, &["nope".into()]).is_err());
    }

    #[test]
    fn slot_name_is_lowercased_and_bounded() {
        assert_eq!(slot_name("Plan").unwrap(), "improv_plan");
        assert!(slot_name(&"x".repeat(MAX_IDENT)).is_err());
    }
}
