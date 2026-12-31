//! The formula compiler: `core_model::Formula` -> `TypedExpr` -> `PlanNode`.
//!
//! Phase 1 of `AGENT_STEERING.md`. Two passes:
//!   1. `infer` — walk the AST, infer value type + dimension for each node,
//!      resolving measure references against the model's measure metadata.
//!      Catches structural errors (dimension mismatch) and type errors.
//!   2. `build_plan` — lower the typed tree to a `PlanNode` graph, inserting
//!      `Join` nodes to align operand dimensions and `Aggregate` nodes for
//!      aggregation functions.
//!
//! IMPLEMENTED. This file defines the public API contract and both passes.

use crate::plan::{completes, PlanNode, PlanNodeKind};
use crate::typed::{Bound, Dim, ResolvedDimSpec, TypeInfo, TypedExpr, TypedExprKind};
use improv_core_model::functions::{self, Arg, Kind, Ret};
use improv_core_model::{
    BinaryOp, Category, CategoryId, DimensionSpec, Expr, Formula, FuncId, Item, ItemId, Measure,
    MeasureId, UnaryOp, ValueType,
};
use std::collections::HashMap;

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum CompileError {
    #[error("unknown measure referenced in formula: {0:?}")]
    UnknownMeasure(MeasureId),
    #[error("unknown function: {0:?}")]
    UnknownFunction(improv_core_model::FuncId),
    #[error("type mismatch: {0}")]
    TypeMismatch(String),
    #[error("dimension mismatch: {0}")]
    DimensionMismatch(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

pub type Result<T> = std::result::Result<T, CompileError>;

/// Read-only context for compilation: the model's measures, and its
/// categories (their items' order and names) when the caller has a model.
pub struct CompileContext<'m> {
    pub measures: &'m HashMap<MeasureId, Measure>,
    /// `None` without a model: positional forms (`PREV`, `POSITION`,
    /// ordered reductions) then order items by id.
    pub categories: Option<&'m HashMap<CategoryId, Category>>,
    /// Item names, for `@ITEM`.
    pub items: Option<&'m HashMap<ItemId, Item>>,
    /// The model's named LAMBDAs, expanded where called.
    pub lambdas: Option<&'m improv_core_model::Model>,
}

impl<'m> CompileContext<'m> {
    /// A context with measures only (scalar formulas, type checks).
    pub fn new(measures: &'m HashMap<MeasureId, Measure>) -> Self {
        CompileContext {
            measures,
            categories: None,
            items: None,
            lambdas: None,
        }
    }

    /// A context over a whole model.
    pub fn for_model(model: &'m improv_core_model::Model) -> Self {
        CompileContext {
            measures: &model.measures,
            categories: Some(&model.categories),
            items: Some(&model.items),
            lambdas: (!model.lambdas.is_empty()).then_some(model),
        }
    }

    /// Category `c`'s items in order (empty when unknown).
    pub fn items_of(&self, c: CategoryId) -> Vec<ItemId> {
        self.categories
            .and_then(|cs| cs.get(&c))
            .map(|c| c.items.clone())
            .unwrap_or_default()
    }

    /// The name of category `c`, for messages.
    pub fn category_name(&self, c: CategoryId) -> String {
        self.categories
            .and_then(|cs| cs.get(&c))
            .map_or_else(|| format!("{c:?}"), |c| c.name.0.clone())
    }
}

/// Compile a formula for `target` measure into an operator plan.
pub fn compile_formula(
    ctx: &CompileContext,
    target: MeasureId,
    formula: &Formula,
) -> Result<PlanNode> {
    if let Some(args) = top_fixpoint(&formula.expr) {
        return compile_fixpoint(ctx, target, args);
    }
    if formula.referenced_measures().contains(&target) {
        return compile_recurrence(ctx, target, &formula.expr);
    }
    let typed = infer(ctx, target, &formula.expr)?;
    build_plan(ctx, &typed)
}

/// The arguments of a formula that is a `FIXPOINT` call.
fn top_fixpoint(e: &Expr) -> Option<&[Expr]> {
    match e {
        Expr::Call(f, args) if f.0 == dim::FIXPOINT => Some(args),
        _ => None,
    }
}

/// The most rounds a `FIXPOINT` may run: its `max_iter` is at most this.
pub const FIXPOINT_MAX_ITER: u32 = 10_000;

/// `FIXPOINT(init, LAMBDA(r, body), [max_iter = 100], [tolerance = 1e-10])`,
/// a measure's whole formula; the options are constant numbers. The engine
/// solves it host-side (`session::Engine`): r = init, then r = body(r) until
/// Σ|body(r) − r| ≤ tolerance or max_iter rounds pass (see
/// [`fixpoint_parts`] for r's type and categories).
fn compile_fixpoint(ctx: &CompileContext, target: MeasureId, args: &[Expr]) -> Result<PlanNode> {
    let usage = || {
        CompileError::Unsupported(
            "FIXPOINT takes (init, LAMBDA(r, body), [max_iter], [tolerance])".into(),
        )
    };
    let [init, body, opts @ ..] = args else {
        return Err(usage());
    };
    if opts.len() > 2 {
        return Err(usage());
    }
    let mut read = init.referenced_measures();
    read.extend(body.referenced_measures());
    if read.contains(&target) {
        return Err(CompileError::Unsupported(
            "FIXPOINT may not read its own measure: the iterate is the LAMBDA's parameter".into(),
        ));
    }
    let opt = |i: usize, default: f64, what: &str| -> Result<f64> {
        let Some(e) = opts.get(i) else {
            return Ok(default);
        };
        match crate::scalar::eval(e, &HashMap::new()) {
            Ok(Some(v)) => v.as_num(),
            _ => None,
        }
        .ok_or_else(|| {
            CompileError::TypeMismatch(format!("FIXPOINT's {what} must be a constant number"))
        })
    };
    let max_iter = opt(0, 100.0, "max_iter")?;
    if !(0.0..=f64::from(FIXPOINT_MAX_ITER)).contains(&max_iter) || max_iter.fract() != 0.0 {
        return Err(CompileError::Unsupported(format!(
            "FIXPOINT's max_iter must be a whole number from 0 to {FIXPOINT_MAX_ITER}"
        )));
    }
    let tolerance = opt(1, 1e-10, "tolerance")?;
    // NaN is not a tolerance either.
    if tolerance.is_nan() || tolerance < 0.0 {
        return Err(CompileError::Unsupported(
            "FIXPOINT's tolerance must be 0 or more".into(),
        ));
    }
    let (_, _, ty) = fixpoint_parts(ctx, target, init, body, MeasureId(SLOT_BASE - 1))?;
    Ok(PlanNode {
        kind: PlanNodeKind::Fixpoint {
            init: init.clone(),
            body: body.clone(),
            max_iter: max_iter as u32,
            tolerance,
        },
        ty,
    })
}

/// A FIXPOINT's two plans: the first iterate, and the body reading the
/// iterate as input measure `r` (the LAMBDA's parameter renamed). The
/// iterate has init's type, and its categories are init's plus any the body
/// adds: `FIXPOINT(1 / @ITEMCOUNT(Src), LAMBDA(r, … SUMPRODUCT(r, M OVER
/// Src) …))` iterates over Src. Init then broadcasts onto every item
/// combination of them, as `FILL` does. The body must keep the iterate's
/// categories and type.
pub(crate) fn fixpoint_parts(
    ctx: &CompileContext,
    target: MeasureId,
    init: &Expr,
    body: &Expr,
    r: MeasureId,
) -> Result<(PlanNode, PlanNode, TypeInfo)> {
    let body = rename_ref(body, functions::lambda_slot(0, 0), r);
    let t0 = infer(ctx, target, init)?;
    let mut dim = t0.ty.dim.clone();
    loop {
        let mut measures = ctx.measures.clone();
        measures.insert(
            r,
            Measure {
                id: r,
                name: improv_core_model::Name("r".into()),
                value_type: t0.ty.value_type,
                categories: dim.categories.clone(),
                kind: improv_core_model::MeasureKind::Input,
                description: None,
                format: None,
            },
        );
        let bctx = CompileContext {
            measures: &measures,
            categories: ctx.categories,
            items: ctx.items,
            lambdas: ctx.lambdas,
        };
        let tb = infer(&bctx, target, &body).map_err(|e| match e {
            CompileError::DimensionMismatch(s) if dim.is_scalar() => {
                CompileError::DimensionMismatch(format!(
                    "{s} (FIXPOINT's r ranges over the initial value's categories, here none: \
                     start from one over them, SEQUENCE(T, x, 0) for x at every item of T)"
                ))
            }
            e => e,
        })?;
        if tb.ty.dim != dim {
            if !dim.is_subset_of(&tb.ty.dim) {
                return Err(CompileError::DimensionMismatch(format!(
                    "FIXPOINT: the body ranges over {} but the iterate over {}: the body must \
                     keep the iterate's categories",
                    dims_text(ctx, &tb.ty.dim),
                    dims_text(ctx, &dim)
                )));
            }
            dim = tb.ty.dim;
            continue;
        }
        if tb.ty.value_type != t0.ty.value_type && !is_error_only(&t0) {
            return Err(CompileError::TypeMismatch(format!(
                "FIXPOINT: the initial value is {:?} but the body yields {:?}",
                t0.ty.value_type, tb.ty.value_type
            )));
        }
        if ctx.categories.is_none() && !dim.is_scalar() {
            return Err(CompileError::Unsupported(
                "FIXPOINT needs the model's categories".into(),
            ));
        }
        let ty = TypeInfo {
            value_type: tb.ty.value_type,
            dim: dim.clone(),
        };
        let first = if t0.ty.dim == dim {
            t0
        } else {
            let grid = dim
                .categories
                .iter()
                .map(|c| (*c, ctx.items_of(*c)))
                .collect();
            TypedExpr {
                ty: TypeInfo {
                    value_type: t0.ty.value_type,
                    dim,
                },
                kind: TypedExprKind::Coalesce {
                    args: vec![t0],
                    grid: Some(grid),
                },
            }
        };
        return Ok((build_plan(ctx, &first)?, build_plan(&bctx, &tb)?, ty));
    }
}

/// `e` with every reference to measure `from` made a reference to `to`.
fn rename_ref(e: &Expr, from: MeasureId, to: MeasureId) -> Expr {
    match e {
        Expr::Ref(r, s) if *r == from => Expr::Ref(to, s.clone()),
        Expr::UnaryOp(o, a) => Expr::UnaryOp(*o, Box::new(rename_ref(a, from, to))),
        Expr::BinaryOp(o, a, b) => Expr::BinaryOp(
            *o,
            Box::new(rename_ref(a, from, to)),
            Box::new(rename_ref(b, from, to)),
        ),
        Expr::Call(f, a) => Expr::Call(*f, a.iter().map(|x| rename_ref(x, from, to)).collect()),
        other => other.clone(),
    }
}

/// The shape a new derived measure `target` named `name` takes from its
/// formula: its value type and its categories, as the engine computes them
/// (an `OVER` drops categories, `@ITEM` is text, `DATE` a date). A formula
/// that reads the measure itself (a `PREV` recurrence) is typed with a
/// provisional measure over the categories of the other measures it reads.
pub fn derived_shape(
    model: &improv_core_model::Model,
    target: MeasureId,
    name: &str,
    formula: &Formula,
) -> Result<(ValueType, Vec<CategoryId>)> {
    let ctx = CompileContext::for_model(model);
    if let Some(args) = top_fixpoint(&formula.expr) {
        let p = compile_fixpoint(&ctx, target, args)?;
        return Ok((p.ty.value_type, p.ty.dim.categories));
    }
    if !formula.referenced_measures().contains(&target) {
        let t = infer(&ctx, target, &formula.expr)?;
        return Ok((t.ty.value_type, t.ty.dim.categories));
    }
    // A recurrence: the measure's categories are its inputs' union.
    let mut cats: Vec<CategoryId> = Vec::new();
    for m in formula.referenced_measures() {
        if let Some(measure) = model.measures.get(&m).filter(|_| m != target) {
            cats.extend(measure.categories.iter().copied());
        }
    }
    let cats = Dim::of(cats).categories;
    let mut provisional = model.measures.clone();
    let existing = model.measures.get(&target).map(|m| m.value_type);
    for vt in existing.into_iter().chain([
        ValueType::Number,
        ValueType::Text,
        ValueType::Boolean,
        ValueType::DateTime,
    ]) {
        provisional.insert(
            target,
            Measure {
                id: target,
                name: improv_core_model::Name(name.to_string()),
                value_type: vt,
                categories: cats.clone(),
                kind: improv_core_model::MeasureKind::Derived(formula.clone()),
                description: None,
                format: None,
            },
        );
        let pctx = CompileContext {
            measures: &provisional,
            ..CompileContext::for_model(model)
        };
        match compile_recurrence(&pctx, target, &formula.expr) {
            Ok(_) => return Ok((vt, cats)),
            Err(CompileError::TypeMismatch(_)) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(CompileError::TypeMismatch(format!(
        "{name}'s formula has no consistent type"
    )))
}

/// Give derived measure `changed` the type and categories its formula
/// computes ([`derived_shape`]), and then each formula that reads it, directly
/// or not. Call it after a measure's formula changed, or an input measure's
/// categories: a measure with another shape than its formula's shows blank.
/// Categories that stay the same keep their order (the default axes).
///
/// A formula that is switched off keeps its shape, so one that no longer
/// compiles stops no edit; call this when it is switched on. The error says
/// why `changed` does not compile, or names the first reader that does not (the
/// others still get their shapes) or the cycle.
pub fn reshape(
    model: &mut improv_core_model::Model,
    changed: MeasureId,
) -> std::result::Result<(), String> {
    if let Err(e) = reshape_one(model, changed) {
        if !model.measures[&changed].formula_disabled() {
            return Err(e.to_string());
        }
    }
    let all: Vec<MeasureId> = model.measures.keys().copied().collect();
    let order: Vec<(MeasureId, Vec<MeasureId>)> = crate::dataflow::derived_build_order(model, &all)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|(id, f)| (id, f.referenced_measures()))
        .collect();
    // The caller may have given `changed` its shape already, so its readers
    // are looked at whether or not it moved here.
    let mut moved = std::collections::HashSet::from([changed]);
    let mut broken = None;
    for (id, reads) in order {
        if id == changed || !reads.iter().any(|m| moved.contains(m)) {
            continue;
        }
        match reshape_one(model, id) {
            Ok(true) => {
                moved.insert(id);
            }
            Ok(false) => {}
            Err(e) => {
                broken.get_or_insert_with(|| format!("{}: {e}", model.measures[&id].name));
            }
        }
    }
    broken.map_or(Ok(()), Err)
}

/// Give derived measure `id` its formula's shape; whether it had another.
fn reshape_one(model: &mut improv_core_model::Model, id: MeasureId) -> Result<bool> {
    let shape = match model.measures.get(&id).map(|m| (m, &m.kind)) {
        Some((m, improv_core_model::MeasureKind::Derived(f))) => {
            derived_shape(model, id, &m.name.0, f)?
        }
        _ => return Ok(false),
    };
    let (value_type, cats) = shape;
    let m = model.measures.get_mut(&id).expect("read above");
    let same = cats.len() == m.categories.len() && cats.iter().all(|c| m.categories.contains(c));
    let moved = !same || m.value_type != value_type;
    if !same {
        m.categories = cats;
    }
    m.value_type = value_type;
    Ok(moved)
}

/// `SCAN(init, x OVER T, body)` / `REDUCE`: the fold is a recurrence along
/// the items of T where x has a cell (the accumulator is the value at the
/// last of them, `init` before the first; the value is `x` at this item), and
/// REDUCE keeps its last value.
fn compile_fold(ctx: &CompileContext, last: bool, args: &[Expr]) -> Result<PlanNode> {
    let (init, x, body) = match args {
        [i, Expr::Ref(x, spec), b] if spec.over.len() == 1 => (i, (*x, spec.over[0]), b),
        _ => {
            return Err(CompileError::Unsupported(
                "a fold needs (init, x OVER Category, LAMBDA(acc, v, body))".into(),
            ))
        }
    };
    let (xid, cat) = x;
    let m = ctx
        .measures
        .get(&xid)
        .ok_or(CompileError::UnknownMeasure(xid))?;
    if !m.categories.contains(&cat) {
        return Err(CompileError::DimensionMismatch(format!(
            "{} does not range over {}",
            m.name.0,
            ctx.category_name(cat)
        )));
    }
    let k = functions::lambda_index(body);
    let (acc, val) = (functions::lambda_slot(k, 0), functions::lambda_slot(k, 1));
    let body = rename_ref(body, val, xid);
    crate::scalar::check(&body).map_err(|e| {
        CompileError::Unsupported(format!("a fold's LAMBDA body must be scalar: {e}"))
    })?;
    crate::scalar::check(init).map_err(|e| {
        CompileError::Unsupported(format!("a fold's initial value must be scalar: {e}"))
    })?;
    // Type: the accumulator has the initial value's type.
    let init_t = infer(ctx, xid, init)?;
    let mut measures = ctx.measures.clone();
    measures.insert(
        acc,
        Measure {
            id: acc,
            value_type: init_t.ty.value_type,
            ..m.clone()
        },
    );
    let tctx = CompileContext {
        measures: &measures,
        categories: ctx.categories,
        items: ctx.items,
        lambdas: ctx.lambdas,
    };
    let typed = infer(&tctx, xid, &body)?;
    if typed.ty.value_type != init_t.ty.value_type && !is_error_only(&init_t) {
        return Err(CompileError::TypeMismatch(format!(
            "a fold's accumulator starts as {:?} but the LAMBDA yields {:?}",
            init_t.ty.value_type, typed.ty.value_type
        )));
    }
    let mut ids: Vec<MeasureId> = body.referenced_measures();
    ids.extend(init.referenced_measures());
    ids.retain(|i| *i != acc && *i != xid);
    ids.sort();
    ids.dedup();
    // The folded measure first, also when the body ignores its value.
    ids.insert(0, xid);
    let own = Dim::of(m.categories.clone());
    let mut refs = Vec::new();
    for id in ids {
        let r = infer_ref(ctx, id, &DimensionSpec::default())?;
        if !r.ty.dim.is_subset_of(&own) {
            return Err(CompileError::DimensionMismatch(format!(
                "a fold over {} may only read measures within its categories",
                m.name.0
            )));
        }
        refs.push((id, build_plan(ctx, &r)?));
    }
    let ty = TypeInfo {
        value_type: typed.ty.value_type,
        dim: own.clone(),
    };
    let scan = PlanNode {
        kind: PlanNodeKind::Recurrence {
            body,
            refs,
            slots: vec![(acc, 1, Some(init.clone()))],
            cat,
            order: ctx.items_of(cat),
            fold: true,
        },
        ty: ty.clone(),
    };
    if !last {
        return Ok(scan);
    }
    let kept: Vec<CategoryId> = own
        .categories
        .iter()
        .copied()
        .filter(|c| *c != cat)
        .collect();
    Ok(PlanNode {
        kind: PlanNodeKind::Aggregate {
            inputs: vec![scan],
            params: vec![],
            pred: None,
            group_by: kept.clone(),
            func: FuncId(907), // LAST
            order: vec![(cat, ctx.items_of(cat))],
            window: None,
            per_item: false,
            into: Vec::new(),
            flat: false,
            ties: false,
        },
        ty: TypeInfo {
            value_type: ty.value_type,
            dim: Dim::of(kept),
        },
    })
}

/// The first placeholder id for a recurrence's own earlier values.
const SLOT_BASE: u32 = u32::MAX - 1024;

/// A formula that reads its own measure through `PREV(M, T, n, [default])`
/// (`Bal = PREV(Bal, Time, 1, Open) + Flow`): an ordered scan along `T`.
/// Every self-reference must be such a `PREV` along one category; the rest
/// of the formula must be scalar (no aggregation, no other positional
/// function), and its references must together range over the measure's
/// categories (they supply the cells).
fn compile_recurrence(ctx: &CompileContext, target: MeasureId, expr: &Expr) -> Result<PlanNode> {
    let m = ctx
        .measures
        .get(&target)
        .ok_or(CompileError::UnknownMeasure(target))?;
    let bad = |why: &str| {
        CompileError::Unsupported(format!(
            "{} refers to itself; {why} (write PREV({0}, Category, n, default))",
            m.name.0
        ))
    };
    let mut slots: Vec<(MeasureId, i64, Option<Expr>)> = Vec::new();
    let mut cat: Option<CategoryId> = None;
    // Replace each PREV(target, T, n, d) with a placeholder reference.
    fn rewrite(
        e: &Expr,
        target: MeasureId,
        slots: &mut Vec<(MeasureId, i64, Option<Expr>)>,
        cat: &mut Option<CategoryId>,
        bad: &dyn Fn(&str) -> CompileError,
    ) -> Result<Expr> {
        Ok(match e {
            Expr::Call(f, args)
                if f.0 == dim::PREV
                    && matches!(args.first(), Some(Expr::Ref(r, _)) if *r == target) =>
            {
                let Some(Expr::Category(c)) = args.get(1) else {
                    return Err(bad("PREV needs a category"));
                };
                if cat.is_some_and(|x| x != *c) {
                    return Err(bad("every PREV of it must run along the same category"));
                }
                *cat = Some(*c);
                let n = match args.get(2) {
                    None => 1,
                    Some(Expr::Literal(improv_core_model::Value::Number(n)))
                        if n.fract() == 0.0 && *n >= 1.0 =>
                    {
                        *n as i64
                    }
                    Some(_) => return Err(bad("PREV of itself needs a whole number of items ≥ 1")),
                };
                let default = args.get(3).cloned();
                if default
                    .as_ref()
                    .is_some_and(|d| d.referenced_measures().contains(&target))
                {
                    return Err(bad("the default must not refer to it"));
                }
                let id = MeasureId(SLOT_BASE + slots.len() as u32);
                slots.push((id, n, default));
                Expr::Ref(id, DimensionSpec::default())
            }
            Expr::Ref(r, _) if *r == target => {
                return Err(bad("only PREV may read its earlier values"))
            }
            Expr::UnaryOp(op, a) => {
                Expr::UnaryOp(*op, Box::new(rewrite(a, target, slots, cat, bad)?))
            }
            Expr::BinaryOp(op, a, b) => Expr::BinaryOp(
                *op,
                Box::new(rewrite(a, target, slots, cat, bad)?),
                Box::new(rewrite(b, target, slots, cat, bad)?),
            ),
            Expr::Call(f, args) => Expr::Call(
                *f,
                args.iter()
                    .map(|a| rewrite(a, target, slots, cat, bad))
                    .collect::<Result<_>>()?,
            ),
            other => other.clone(),
        })
    }
    let body = rewrite(expr, target, &mut slots, &mut cat, &bad)?;
    let cat = cat.ok_or_else(|| bad("only PREV may read its earlier values"))?;
    if !m.categories.contains(&cat) {
        return Err(bad("PREV must run along one of its own categories"));
    }
    crate::scalar::check(&body).map_err(|e| bad(&format!("the rest must be scalar: {e}")))?;
    for (_, _, d) in &slots {
        if let Some(d) = d {
            crate::scalar::check(d)
                .map_err(|e| bad(&format!("the default must be scalar: {e}")))?;
        }
    }
    // Type the body with each placeholder standing for the measure itself.
    let mut measures = ctx.measures.clone();
    for (id, _, _) in &slots {
        measures.insert(
            *id,
            Measure {
                id: *id,
                ..m.clone()
            },
        );
    }
    let typed_ctx = CompileContext {
        measures: &measures,
        categories: ctx.categories,
        items: ctx.items,
        lambdas: ctx.lambdas,
    };
    let typed = infer(&typed_ctx, target, &body)?;
    if typed.ty.value_type != m.value_type {
        return Err(CompileError::TypeMismatch(format!(
            "{} is {:?} but its formula yields {:?}",
            m.name.0, m.value_type, typed.ty.value_type
        )));
    }
    // The other measures the body and defaults read, each a plain input to
    // align on the measure's categories.
    let mut ids: Vec<MeasureId> = body.referenced_measures();
    for (_, _, d) in &slots {
        ids.extend(d.iter().flat_map(|d| d.referenced_measures()));
    }
    ids.retain(|i| i.0 < SLOT_BASE);
    ids.sort();
    ids.dedup();
    let mut refs = Vec::new();
    let mut dim = Dim::scalar();
    for id in ids {
        let r = infer_ref(ctx, id, &DimensionSpec::default())?;
        if !r.ty.dim.is_subset_of(&Dim::of(m.categories.clone())) {
            return Err(bad("it may only read measures within its own categories"));
        }
        dim = dim.union(&r.ty.dim);
        refs.push((id, build_plan(ctx, &r)?));
    }
    if dim != Dim::of(m.categories.clone()) {
        return Err(bad(
            "the measures it reads must together range over all of its categories",
        ));
    }
    Ok(PlanNode {
        kind: PlanNodeKind::Recurrence {
            body,
            refs,
            slots,
            cat,
            order: ctx.items_of(cat),
            fold: false,
        },
        ty: TypeInfo {
            value_type: m.value_type,
            dim,
        },
    })
}

/// Whether `f` is an aggregation (`SUM(x OVER T)`), per the registry.
pub(crate) fn is_aggregation(f: FuncId) -> bool {
    functions::is_aggregation(f)
}

/// The lazy functions' ids (see `functions::CORE`).
pub(crate) mod lazy {
    pub const IF: u32 = 30;
    pub const IFS: u32 = 31;
    pub const SWITCH: u32 = 32;
    pub const CHOOSE: u32 = 33;
    pub const IFERROR: u32 = 34;
    pub const IFNA: u32 = 35;
    pub const CLEARERROR: u32 = 36;
    pub const CLEARZERO: u32 = 37;
    pub const COALESCE: u32 = 41;
    /// `FILL` sits with the dimensional functions (it reads categories).
    pub const FILL: u32 = 919;
}

/// Pass 1: type + dimension inference.
#[allow(
    clippy::only_used_in_recursion,
    reason = "`target` is threaded for future error context and recursive calls"
)]
pub fn infer(ctx: &CompileContext, target: MeasureId, expr: &Expr) -> Result<TypedExpr> {
    // On the caller's thread, once a tree level: grow the stack as needed.
    improv_core_model::grow_stack(|| infer_here(ctx, target, expr))
}

fn infer_here(ctx: &CompileContext, target: MeasureId, expr: &Expr) -> Result<TypedExpr> {
    // A named LAMBDA call types as its expansion.
    if let Expr::Call(f, _) = expr {
        if functions::named_lambda_of(*f).is_some() {
            let model = ctx.lambdas.ok_or(CompileError::UnknownFunction(*f))?;
            let e = model
                .expand_lambdas(expr)
                .map_err(CompileError::Unsupported)?;
            return infer(ctx, target, &e);
        }
    }
    match expr {
        Expr::Literal(v) => {
            let value_type = v.type_of().ok_or_else(|| {
                CompileError::TypeMismatch("error literal has no value type".into())
            })?;
            Ok(TypedExpr {
                kind: TypedExprKind::Literal(v.clone()),
                ty: TypeInfo {
                    value_type,
                    dim: Dim::scalar(),
                },
            })
        }
        Expr::Ref(mid, spec) => {
            let typed = infer_ref(ctx, *mid, spec)?;
            // Outside an aggregation nothing collapses the categories a
            // `[…]` list leaves out: the cells would keep them while the type
            // said otherwise. Refuse, and say how to collapse one.
            let m = &ctx.measures[mid];
            if let Some(c) = m
                .categories
                .iter()
                .find(|c| !typed.ty.dim.categories.contains(c))
            {
                let c = ctx.category_name(*c);
                return Err(CompileError::DimensionMismatch(format!(
                    "{0}[…] leaves out category {c}, which only an aggregation \
                     can collapse: write SUM({0} OVER {c}) (or AVERAGE/MIN/MAX)",
                    m.name.0
                )));
            }
            Ok(typed)
        }
        Expr::Category(c) => Err(CompileError::TypeMismatch(format!(
            "category {} is not a value; use it as a function argument (POSITION({0}))",
            ctx.category_name(*c)
        ))),
        Expr::UnaryOp(op, e) => {
            let inner = infer(ctx, target, e)?;
            let want = match op {
                UnaryOp::Neg => ValueType::Number,
                UnaryOp::Not => ValueType::Boolean,
            };
            if inner.ty.value_type != want {
                return Err(CompileError::TypeMismatch(format!(
                    "unary {op:?} expects {want:?}, got {:?}",
                    inner.ty.value_type
                )));
            }
            let ty = inner.ty.clone();
            Ok(TypedExpr {
                kind: TypedExprKind::UnaryOp(*op, Box::new(inner)),
                ty,
            })
        }
        Expr::BinaryOp(op, l, r) => {
            let lt = infer(ctx, target, l)?;
            let rt = infer(ctx, target, r)?;
            let value_type = binop_result_type(*op, &lt, &rt)?;

            // Broadcastable: one dim is a subset of the other; or they share
            // a category, a join over it (`A[R, K] * B[K, C]` spans R × K × C,
            // so `SUM(AB OVER K)` is the matrix product); or one side reads
            // no measure (positions and literals are not data, so
            // `POSITION(R) * 10 + POSITION(C)` spans R × C). Two measures
            // with no category in common are refused as a likely mistake.
            let shares = lt
                .ty
                .dim
                .categories
                .iter()
                .any(|c| rt.ty.dim.categories.contains(c));
            let dim = if lt.ty.dim.is_subset_of(&rt.ty.dim) {
                rt.ty.dim.clone()
            } else if rt.ty.dim.is_subset_of(&lt.ty.dim) {
                lt.ty.dim.clone()
            } else if shares
                || l.referenced_measures().is_empty()
                || r.referenced_measures().is_empty()
            {
                lt.ty.dim.union(&rt.ty.dim)
            } else {
                return Err(CompileError::DimensionMismatch(format!(
                    "{} ranges over {} and {} over {}: they share no category, so no \
                     cell has both (neither operand dim is a subset of the other). Reduce \
                     one first, e.g. SUM({} OVER {}), or give them a category in common",
                    operand_name(ctx, l),
                    dims_text(ctx, &lt.ty.dim),
                    operand_name(ctx, r),
                    dims_text(ctx, &rt.ty.dim),
                    operand_name(ctx, r),
                    rt.ty
                        .dim
                        .categories
                        .first()
                        .map_or_else(String::new, |c| ctx.category_name(*c)),
                )));
            };
            Ok(TypedExpr {
                kind: TypedExprKind::BinaryOp(*op, Box::new(lt), Box::new(rt)),
                ty: TypeInfo { value_type, dim },
            })
        }
        Expr::Call(func, args) if !is_aggregation(*func) => {
            let def = functions::by_id(*func).ok_or(CompileError::UnknownFunction(*func))?;
            if !def.accepts(args.len()) {
                return Err(CompileError::Unsupported(format!(
                    "{} expects {}, got {} argument(s)",
                    def.name,
                    def.signature(),
                    args.len()
                )));
            }
            if def.id.0 == dim::SCAN || def.id.0 == dim::REDUCE {
                let plan = compile_fold(ctx, def.id.0 == dim::REDUCE, args)?;
                let ty = plan.ty.clone();
                return Ok(TypedExpr {
                    kind: TypedExprKind::Plan(Box::new(plan)),
                    ty,
                });
            }
            if def.id.0 == dim::FIXPOINT {
                return Err(CompileError::Unsupported(
                    "FIXPOINT must be a measure's whole formula: define it as its own measure"
                        .into(),
                ));
            }
            if let Some(t) = infer_dimensional(ctx, target, def, args)? {
                return Ok(t);
            }
            if def.kind == Kind::Lazy {
                return infer_lazy(ctx, target, def, args);
            }
            let typed_args: Vec<TypedExpr> = args
                .iter()
                .map(|a| infer(ctx, target, a))
                .collect::<Result<_>>()?;
            for (i, a) in typed_args.iter().enumerate() {
                check_arg(def, i, a)?;
            }
            let dim = union_dim(ctx, def.name, typed_args.iter().map(|a| &a.ty.dim))?;
            let Ret::Fixed(value_type) = def.ret else {
                unreachable!("only lazy functions unify their return type")
            };
            Ok(TypedExpr {
                kind: TypedExprKind::Call(*func, typed_args),
                ty: TypeInfo { value_type, dim },
            })
        }
        Expr::Call(func, args) => infer_aggregate(ctx, target, *func, args),
    }
}

/// The ids of the dimensional functions (see `functions/dimensional.rs`).
mod dim {
    pub const POSITION: u32 = 900;
    pub const ITEM: u32 = 901;
    pub const ID: u32 = 902;
    pub const ITEMCOUNT: u32 = 903;
    pub const PREV: u32 = 904;
    pub const NEXT: u32 = 905;
    pub const SCAN: u32 = 911;
    pub const REDUCE: u32 = 912;
    pub const RELABEL: u32 = 920;
    pub const SWAP: u32 = 921;
    pub const FIXPOINT: u32 = 922;
}

/// `POSITION`, `@ITEM`, `@ID`, `@ITEMCOUNT`, `PREV` and `NEXT`, which read
/// the categories; `None` for any other function.
fn infer_dimensional(
    ctx: &CompileContext,
    target: MeasureId,
    def: &functions::FnDef,
    args: &[Expr],
) -> Result<Option<TypedExpr>> {
    let cat = |e: &Expr| match e {
        Expr::Category(c) => Ok(*c),
        _ => Err(CompileError::TypeMismatch(format!(
            "{} takes a category name ({})",
            def.name,
            def.signature()
        ))),
    };
    let items_of = |c: CategoryId| {
        let items = ctx.items_of(c);
        if items.is_empty() && ctx.categories.is_none() {
            return Err(CompileError::Unsupported(format!(
                "{} needs the model's categories",
                def.name
            )));
        }
        Ok(items)
    };
    let name_of = |i: ItemId| {
        ctx.items
            .and_then(|m| m.get(&i))
            .map_or_else(|| format!("{}", i.0), |it| it.name.0.clone())
    };
    let items_node = |c: CategoryId, vals: Vec<(ItemId, improv_core_model::Value)>, vt| TypedExpr {
        kind: TypedExprKind::Items(c, vals),
        ty: TypeInfo {
            value_type: vt,
            dim: Dim::of(vec![c]),
        },
    };
    use improv_core_model::Value;
    Ok(Some(match def.id.0 {
        dim::POSITION => {
            let c = cat(&args[0])?;
            let vals = items_of(c)?
                .into_iter()
                .enumerate()
                .map(|(i, it)| (it, Value::Number(i as f64 + 1.0)))
                .collect();
            items_node(c, vals, ValueType::Number)
        }
        dim::ITEM | dim::ID => {
            let c = cat(&args[0])?;
            let vals = items_of(c)?
                .into_iter()
                .map(|it| (it, Value::Text(name_of(it))))
                .collect();
            items_node(c, vals, ValueType::Text)
        }
        dim::ITEMCOUNT => {
            let c = cat(&args[0])?;
            let n = items_of(c)?.len();
            TypedExpr {
                kind: TypedExprKind::Literal(Value::Number(n as f64)),
                ty: TypeInfo {
                    value_type: ValueType::Number,
                    dim: Dim::scalar(),
                },
            }
        }
        dim::PREV | dim::NEXT => {
            let input = infer(ctx, target, &args[0])?;
            let c = cat(&args[1])?;
            if !input.ty.dim.categories.contains(&c) {
                return Err(CompileError::DimensionMismatch(format!(
                    "{}: the value does not range over {}",
                    def.name,
                    ctx.category_name(c)
                )));
            }
            let n = match args.get(2) {
                None => 1,
                Some(Expr::Literal(Value::Number(n))) if n.fract() == 0.0 && *n >= 0.0 => *n as i64,
                Some(Expr::UnaryOp(UnaryOp::Neg, inner)) if matches!(**inner, Expr::Literal(Value::Number(n)) if n.fract() == 0.0) =>
                {
                    let Expr::Literal(Value::Number(n)) = **inner else {
                        unreachable!()
                    };
                    -(n as i64)
                }
                Some(_) => {
                    return Err(CompileError::Unsupported(format!(
                        "{} takes a whole number of items as its third argument",
                        def.name
                    )))
                }
            };
            let default = match args.get(3) {
                Some(d) => {
                    let d = infer(ctx, target, d)?;
                    if d.ty.value_type != input.ty.value_type && !is_error_only(&d) {
                        return Err(CompileError::TypeMismatch(format!(
                            "{} default must be {:?}, got {:?}",
                            def.name, input.ty.value_type, d.ty.value_type
                        )));
                    }
                    if !d.ty.dim.is_subset_of(&input.ty.dim) {
                        return Err(CompileError::DimensionMismatch(format!(
                            "{} default ranges over more categories than the value",
                            def.name
                        )));
                    }
                    Some(Box::new(d))
                }
                None => None,
            };
            let ty = input.ty.clone();
            TypedExpr {
                kind: TypedExprKind::Shift {
                    input: Box::new(input),
                    cat: c,
                    offset: if def.id.0 == dim::PREV { -n } else { n },
                    default,
                },
                ty,
            }
        }
        dim::RELABEL | dim::SWAP => {
            let input = infer(ctx, target, &args[0])?;
            let (a, b) = (cat(&args[1])?, cat(&args[2])?);
            let has = |c| input.ty.dim.categories.contains(&c);
            let swap = def.id.0 == dim::SWAP;
            let (an, bn) = (ctx.category_name(a), ctx.category_name(b));
            if a == b {
                return Err(CompileError::DimensionMismatch(format!(
                    "{}: {an} is both categories",
                    def.name
                )));
            }
            if !has(a) || swap && !has(b) {
                let missing = if has(a) { &bn } else { &an };
                return Err(CompileError::DimensionMismatch(format!(
                    "{}: the value does not range over {missing}",
                    def.name
                )));
            }
            if !swap && has(b) {
                return Err(CompileError::DimensionMismatch(format!(
                    "RELABEL: the value already ranges over {bn}; SWAP exchanges two \
                     categories it has"
                )));
            }
            // Items correspond by name; one with no namesake maps nowhere.
            let pairs = |from: CategoryId, to: CategoryId| -> Result<Vec<(ItemId, ItemId)>> {
                let names: HashMap<String, ItemId> =
                    items_of(to)?.into_iter().map(|i| (name_of(i), i)).collect();
                Ok(items_of(from)?
                    .into_iter()
                    .filter_map(|i| names.get(&name_of(i)).map(|j| (i, *j)))
                    .collect())
            };
            let mut maps = vec![(a, b, pairs(a, b)?)];
            if swap {
                maps.push((b, a, pairs(b, a)?));
            }
            let mut cats = input.ty.dim.categories.clone();
            if !swap {
                cats.retain(|c| *c != a);
                cats.push(b);
            }
            let ty = TypeInfo {
                value_type: input.ty.value_type,
                dim: Dim::of(cats),
            };
            TypedExpr {
                kind: TypedExprKind::Remap {
                    input: Box::new(input),
                    maps,
                },
                ty,
            }
        }
        _ => return Ok(None),
    }))
}

/// A reduction `AGG(args…)`: the registry's reduced arguments (measure
/// references carrying the `OVER` categories) are aligned on their full
/// coordinate; the others are parameters with one value per group.
fn infer_aggregate(
    ctx: &CompileContext,
    target: MeasureId,
    func: FuncId,
    args: &[Expr],
) -> Result<TypedExpr> {
    let def = functions::by_id(func).ok_or(CompileError::UnknownFunction(func))?;
    let mut pred = None;
    let mut window = None;
    let mut into: Vec<CategoryId> = Vec::new();
    let mut rest: Vec<&Expr> = Vec::new();
    for a in args {
        match a {
            Expr::Call(id, k) if *id == functions::INTO => {
                for c in k {
                    match c {
                        Expr::Category(c) if !into.contains(c) => into.push(*c),
                        _ => return Err(CompileError::Unsupported("malformed INTO".into())),
                    }
                }
                if into.is_empty() {
                    return Err(CompileError::Unsupported("malformed INTO".into()));
                }
            }
            Expr::Call(id, p) if *id == functions::WHERE => {
                let t = infer(ctx, target, &p[0])?;
                if t.ty.value_type != ValueType::Boolean {
                    return Err(CompileError::TypeMismatch(format!(
                        "WHERE needs a Boolean condition, got {:?}",
                        t.ty.value_type
                    )));
                }
                pred = Some(Box::new(t));
            }
            Expr::Call(id, b) if *id == functions::WINDOW => {
                window = Some((bound(&b[0])?, bound(&b[1])?));
            }
            other => rest.push(other),
        }
    }
    if !def.accepts(rest.len()) {
        return Err(CompileError::Unsupported(format!(
            "{} expects {}, got {} argument(s)",
            def.name,
            def.signature(),
            rest.len()
        )));
    }
    let mut inputs = Vec::new();
    let mut params = Vec::new();
    // Over::Leading: the registry lists (y, x, options…); every further
    // reduced argument checks as x, and the options follow from position
    // `min`.
    let leading = match def.over {
        functions::Over::Leading(min) => Some((
            min,
            rest.iter()
                .enumerate()
                .filter(|(i, a)| def.reduced(*i, a))
                .count(),
        )),
        _ => None,
    };
    let slot = |i: usize| match leading {
        Some((min, n)) if i >= n => i - n + min,
        Some((min, _)) if i >= min => min - 1,
        _ => i,
    };
    for (i, a) in rest.iter().enumerate() {
        let si = slot(i);
        if def.reduced(i, a) {
            let t = match a {
                // The aggregation collapses what the `[…]` list leaves out.
                Expr::Ref(mid, spec) => infer_ref(ctx, *mid, spec)?,
                _ => {
                    return Err(CompileError::Unsupported(format!(
                        "{} argument {} must be a measure reference",
                        def.name,
                        i + 1
                    )))
                }
            };
            check_arg(def, si, &t)?;
            inputs.push(t);
        } else {
            let t = infer(ctx, target, a)?;
            check_arg(def, si, &t)?;
            params.push(t);
        }
    }
    let first = inputs.first().ok_or_else(|| {
        CompileError::Unsupported(format!("{} needs a measure OVER a category", def.name))
    })?;
    // All reduced measures collapse the same categories. Their other
    // categories broadcast: the rows join on what they share, and the result
    // keeps the union (`SUMPRODUCT(r, M OVER Src)` with r over Src and M over
    // Src × Dst is the product of M and r, per Dst).
    let over = aggregation_over(ctx, first);
    let mut full = first_full_dim(ctx, first);
    let mut kept = first.ty.dim.clone();
    for t in &inputs[1..] {
        // Nothing reduced (no measure has the OVER category): no broadcast,
        // or a typo'd category would silently cross the measures.
        if over.is_empty() && first_full_dim(ctx, t) != full {
            return Err(CompileError::DimensionMismatch(format!(
                "{}: the measures reduced together must range over the same categories, \
                 but one ranges over {} and another over {}, and neither is reduced",
                def.name,
                dims_text(ctx, &full),
                dims_text(ctx, &first_full_dim(ctx, t)),
            )));
        }
        if aggregation_over(ctx, t) != over {
            return Err(CompileError::DimensionMismatch(format!(
                "{}: the measures reduced together must reduce the same categories, \
                 but one is reduced over {} and another over {}",
                def.name,
                dims_text(ctx, &Dim::of(over.clone())),
                dims_text(ctx, &Dim::of(aggregation_over(ctx, t))),
            )));
        }
        full = full.union(&first_full_dim(ctx, t));
        kept = kept.union(&t.ty.dim);
    }
    // No OVER category (`the sum of Quantity` in the CNL) collapses
    // nothing: each group is one cell.
    match (def.kind == Kind::Array, into.first()) {
        (true, None) => {
            return Err(CompileError::Unsupported(format!(
                "{} returns a list: say where it lands, {}(… INTO Category)",
                def.name, def.name
            )))
        }
        (false, Some(_)) => {
            return Err(CompileError::Unsupported(format!(
                "{} returns one value; INTO is for list results",
                def.name
            )))
        }
        _ => {}
    }
    for &k in &into {
        if full.categories.contains(&k) {
            return Err(CompileError::DimensionMismatch(format!(
                "{}: INTO {} must be a category the measure does not range over",
                def.name,
                ctx.category_name(k)
            )));
        }
    }
    let mut kept: Vec<CategoryId> = kept.categories;
    kept.extend(into.iter().copied());
    if window.is_some() || def.kind == Kind::PerItem {
        if over.len() != 1 {
            return Err(CompileError::Unsupported(format!(
                "{} over a window or per item takes exactly one OVER category",
                def.name
            )));
        }
        kept.push(over[0]);
    }
    let dim = Dim::of(kept);
    if let Some(p) = &pred {
        if !p.ty.dim.is_subset_of(&full) {
            return Err(CompileError::DimensionMismatch(format!(
                "{}: the WHERE condition ranges over categories the measure does not",
                def.name
            )));
        }
    }
    // A parameter may range over categories the measure lacks (a lookup:
    // `XLOOKUP(Grade, Key OVER Band, Rate)` with Grade per Employee); the
    // result gains them, and each group reads the whole table. It must not
    // range over a reduced category.
    let mut dim = dim;
    for p in &params {
        if p.ty.dim.categories.iter().any(|c| over.contains(c)) {
            return Err(CompileError::DimensionMismatch(format!(
                "{}: a parameter must not range over the reduced categories",
                def.name
            )));
        }
        dim = dim.union(&p.ty.dim);
    }
    let value_type = match def.ret {
        Ret::Fixed(v) => v,
        Ret::Unify => first.ty.value_type,
        // Argument i's type: a reduced input or a parameter, by position.
        Ret::Arg(i) => {
            let (mut ins, mut ps) = (inputs.iter(), params.iter());
            (0..rest.len())
                .map(|j| {
                    if def.reduced(j, rest[j]) {
                        ins.next()
                    } else {
                        ps.next()
                    }
                })
                .nth(i)
                .flatten()
                .map_or(first.ty.value_type, |t| t.ty.value_type)
        }
    };
    Ok(TypedExpr {
        kind: TypedExprKind::Aggregate {
            func,
            inputs,
            params,
            over,
            pred,
            window,
            into,
        },
        ty: TypeInfo { value_type, dim },
    })
}

/// A reduced reference's dimension before the reduction: its own plus the
/// categories it collapses.
fn first_full_dim(ctx: &CompileContext, t: &TypedExpr) -> Dim {
    t.ty.dim.union(&Dim::of(aggregation_over(ctx, t)))
}

/// Whether a reduced reference's `[…]` list leaves out a category of its
/// measure.
fn leaves_out(ctx: &CompileContext, t: &TypedExpr) -> bool {
    let TypedExprKind::Ref(m, _) = &t.kind else {
        return false;
    };
    let own = ctx.measures.get(m).map_or(0, |m| m.categories.len());
    first_full_dim(ctx, t).categories.len() < own
}

/// A window bound literal (see `functions::WINDOW`).
fn bound(e: &Expr) -> Result<Bound> {
    use improv_core_model::Value;
    match e {
        Expr::Literal(Value::Text(t)) if t == "FIRST" => Ok(Bound::First),
        Expr::Literal(Value::Text(t)) if t == "LAST" => Ok(Bound::Last),
        Expr::Literal(Value::Number(n)) if n.fract() == 0.0 => Ok(Bound::Offset(*n as i64)),
        _ => Err(CompileError::Unsupported("malformed window bound".into())),
    }
}

/// Argument `i` of `def` must have the parameter's type (`Any` takes all).
fn check_arg(def: &functions::FnDef, i: usize, a: &TypedExpr) -> Result<()> {
    let want = match def.param(i) {
        Arg::Any => return Ok(()),
        Arg::Number => ValueType::Number,
        Arg::Text => ValueType::Text,
        Arg::Boolean => ValueType::Boolean,
        Arg::Date => ValueType::DateTime,
        // A date, or a number read as a spreadsheet serial date.
        Arg::DateLike if a.ty.value_type == ValueType::Number => return Ok(()),
        Arg::DateLike => ValueType::DateTime,
        Arg::Category => {
            return Err(CompileError::TypeMismatch(format!(
                "{} argument {} must be a category name ({})",
                def.name,
                i + 1,
                def.signature()
            )))
        }
    };
    // An error-only argument (`NA()`) fits any parameter.
    if a.ty.value_type == want || is_error_only(a) {
        return Ok(());
    }
    Err(CompileError::TypeMismatch(format!(
        "{} argument {} must be {want:?}, got {:?} ({})",
        def.name,
        i + 1,
        a.ty.value_type,
        def.signature()
    )))
}

/// `[Time, Product]` (or `no category`) for an error message.
fn dims_text(ctx: &CompileContext, d: &Dim) -> String {
    if d.categories.is_empty() {
        return "no category".into();
    }
    let names: Vec<String> = d.categories.iter().map(|c| ctx.category_name(*c)).collect();
    format!("[{}]", names.join(", "))
}

/// An operand as the user wrote it, for an error message: a measure's
/// name, else "this expression".
fn operand_name(ctx: &CompileContext, e: &Expr) -> String {
    match e {
        Expr::Ref(id, _) => ctx
            .measures
            .get(id)
            .map_or_else(|| "this expression".into(), |m| m.name.0.clone()),
        _ => "this expression".into(),
    }
}

/// The union of broadcastable dims: each must be a subset of the union so far
/// or contain it, so the dataflow join is well defined.
fn union_dim<'a>(
    ctx: &CompileContext,
    what: &str,
    dims: impl IntoIterator<Item = &'a Dim>,
) -> Result<Dim> {
    let mut dim = Dim::scalar();
    for d in dims {
        if !(dim.is_subset_of(d) || d.is_subset_of(&dim)) {
            return Err(CompileError::DimensionMismatch(format!(
                "{what} arguments not broadcastable: one ranges over {}, another over {}; \
                 an argument's categories must contain or be contained in the others'",
                dims_text(ctx, &dim),
                dims_text(ctx, d)
            )));
        }
        dim = dim.union(d);
    }
    Ok(dim)
}

/// An expression that can only ever be an error (`NA()`, `ERROR("#NUM!")`):
/// its declared type unifies with anything.
fn is_error_only(e: &TypedExpr) -> bool {
    match &e.kind {
        TypedExprKind::Call(f, _) => matches!(f.0, 53 | 54),
        TypedExprKind::Literal(v) => v.is_error(),
        _ => false,
    }
}

fn call(id: u32, args: Vec<Expr>) -> Expr {
    Expr::Call(FuncId(id), args)
}

fn na() -> Expr {
    call(53, vec![])
}

fn value_error() -> Expr {
    call(
        54,
        vec![Expr::Literal(improv_core_model::Value::Text(
            "#VALUE!".into(),
        ))],
    )
}

/// Type a lazy function. `IF` is the primitive; the others are rewritten into
/// nested `IF`s first:
///
/// * `IFS(t1, v1, t2, v2, …)` → `IF(t1, v1, IF(t2, v2, … NA()))`
/// * `SWITCH(e, m1, r1, …, [d])` → `IF(e == m1, r1, … d or NA())`
/// * `CHOOSE(i, v1, …)` → `IF(INT(i) == 1, v1, … #VALUE!)`
/// * `IFERROR(v, a)` → `IF(ISERROR(v), a, v)`, `IFNA` with `ISNA`
/// * `CLEARERROR(v, [a])` → `IF(ISERROR(v), a, v)`, or no cell without `a`
/// * `CLEARZERO(v, [a])` → `IF(v == 0, a, v)`, or no cell without `a`
fn infer_lazy(
    ctx: &CompileContext,
    target: MeasureId,
    def: &functions::FnDef,
    args: &[Expr],
) -> Result<TypedExpr> {
    if def.id.0 == lazy::IF {
        return infer_if(ctx, target, args);
    }
    if def.id.0 == lazy::COALESCE || def.id.0 == lazy::FILL {
        return infer_coalesce(ctx, target, def, args);
    }
    infer(ctx, target, &desugar_lazy(def.id, args)?)
}

/// `COALESCE(a, …, default)` and `FILL(x, default)`: the first argument with
/// a cell, over an outer union of the arguments' cells (no `IF` or join can
/// say "a cell where any of them has one").
///
/// The arguments' categories must nest (`union_dim`); the result ranges over
/// the largest. `COALESCE` has a cell wherever an argument over all of the
/// result's categories has one; an argument over fewer (a literal, a
/// per-Person default under a Person × Year result) broadcasts onto those
/// cells and adds none. `FILL` has a cell at every item combination of x's
/// categories, and its default may not range beyond them.
fn infer_coalesce(
    ctx: &CompileContext,
    target: MeasureId,
    def: &functions::FnDef,
    args: &[Expr],
) -> Result<TypedExpr> {
    let typed: Vec<TypedExpr> = args
        .iter()
        .map(|a| infer(ctx, target, a))
        .collect::<Result<_>>()?;
    let mut value_type = None;
    for t in typed.iter().filter(|t| !is_error_only(t)) {
        match value_type {
            None => value_type = Some(t.ty.value_type),
            Some(v) if v != t.ty.value_type => {
                return Err(CompileError::TypeMismatch(format!(
                    "{} arguments must have the same type, got {v:?} and {:?}",
                    def.name, t.ty.value_type
                )))
            }
            Some(_) => {}
        }
    }
    let value_type = value_type.unwrap_or(typed[0].ty.value_type);
    let dim = union_dim(ctx, def.name, typed.iter().map(|a| &a.ty.dim))?;
    let grid = if def.id.0 == lazy::FILL {
        if dim != typed[0].ty.dim {
            return Err(CompileError::DimensionMismatch(format!(
                "FILL's default ranges over {}, beyond x's {}",
                dims_text(ctx, &dim),
                dims_text(ctx, &typed[0].ty.dim)
            )));
        }
        if ctx.categories.is_none() && !dim.is_scalar() {
            return Err(CompileError::Unsupported(
                "FILL needs the model's categories".into(),
            ));
        }
        Some(
            dim.categories
                .iter()
                .map(|c| (*c, ctx.items_of(*c)))
                .collect(),
        )
    } else {
        None
    };
    Ok(TypedExpr {
        kind: TypedExprKind::Coalesce { args: typed, grid },
        ty: TypeInfo { value_type, dim },
    })
}

/// The nested-`IF` form of a lazy call other than `IF` itself (see
/// [`infer_lazy`]). Shared with the scalar evaluator so both agree.
pub(crate) fn desugar_lazy(id: FuncId, args: &[Expr]) -> Result<Expr> {
    let if_ = |c: Expr, a: Expr, b: Option<Expr>| {
        let mut v = vec![c, a];
        v.extend(b);
        call(lazy::IF, v)
    };
    let not = |e: Expr| Expr::UnaryOp(UnaryOp::Not, Box::new(e));
    Ok(match id.0 {
        lazy::IFS => {
            if !args.len().is_multiple_of(2) {
                return Err(CompileError::Unsupported(
                    "IFS takes test/value pairs".into(),
                ));
            }
            args.chunks(2)
                .rev()
                .fold(na(), |acc, p| if_(p[0].clone(), p[1].clone(), Some(acc)))
        }
        lazy::SWITCH => {
            let (e, rest) = args.split_first().expect("SWITCH has an expression");
            let (pairs, default) = if rest.len() % 2 == 1 {
                (&rest[..rest.len() - 1], rest.last().cloned())
            } else {
                (rest, None)
            };
            pairs
                .chunks(2)
                .rev()
                .fold(default.unwrap_or_else(na), |acc, p| {
                    let test =
                        Expr::BinaryOp(BinaryOp::Eq, Box::new(e.clone()), Box::new(p[0].clone()));
                    if_(test, p[1].clone(), Some(acc))
                })
        }
        lazy::CHOOSE => {
            let (i, vals) = args.split_first().expect("CHOOSE has an index");
            let idx = call(204, vec![i.clone()]); // INT
            vals.iter()
                .enumerate()
                .rev()
                .fold(value_error(), |acc, (k, v)| {
                    let n = Expr::Literal(improv_core_model::Value::Number(k as f64 + 1.0));
                    let test = Expr::BinaryOp(BinaryOp::Eq, Box::new(idx.clone()), Box::new(n));
                    if_(test, v.clone(), Some(acc))
                })
        }
        lazy::IFERROR | lazy::IFNA => {
            let test = call(
                if id.0 == lazy::IFERROR { 50 } else { 52 },
                vec![args[0].clone()],
            );
            if_(test, args[1].clone(), Some(args[0].clone()))
        }
        lazy::CLEARERROR => {
            let test = call(50, vec![args[0].clone()]);
            match args.get(1) {
                Some(alt) => if_(test, alt.clone(), Some(args[0].clone())),
                None => if_(not(test), args[0].clone(), None),
            }
        }
        lazy::CLEARZERO => {
            let zero = Expr::Literal(improv_core_model::Value::Number(0.0));
            let test = Expr::BinaryOp(BinaryOp::Eq, Box::new(args[0].clone()), Box::new(zero));
            match args.get(1) {
                Some(alt) => if_(test, alt.clone(), Some(args[0].clone())),
                None => if_(not(test), args[0].clone(), None),
            }
        }
        _ => return Err(CompileError::UnknownFunction(id)),
    })
}

/// `IF(test, then, [else])`: the test must be Boolean; the branches unify
/// (an error-only branch takes the other's type). A cell exists where the
/// test does and the selected branch does; where the test is an error, the
/// result is that error. The result ranges over the union of the three
/// dims, and the test, joined with at least one branch, must span it (each
/// such branch supplies the coordinates of the categories the test lacks).
fn infer_if(ctx: &CompileContext, target: MeasureId, args: &[Expr]) -> Result<TypedExpr> {
    let typed: Vec<TypedExpr> = args
        .iter()
        .map(|a| infer(ctx, target, a))
        .collect::<Result<_>>()?;
    let (test, branches) = typed.split_first().expect("IF has a test");
    if test.ty.value_type != ValueType::Boolean && !is_error_only(test) {
        return Err(CompileError::TypeMismatch(format!(
            "IF test must be Boolean, got {:?}",
            test.ty.value_type
        )));
    }
    let value_type = match branches {
        [a] => a.ty.value_type,
        [a, b] if is_error_only(a) => b.ty.value_type,
        [a, b] if is_error_only(b) || a.ty.value_type == b.ty.value_type => a.ty.value_type,
        [a, b] => {
            return Err(CompileError::TypeMismatch(format!(
                "IF branches must have the same type, got {:?} and {:?}",
                a.ty.value_type, b.ty.value_type
            )))
        }
        _ => unreachable!("arity checked by the registry"),
    };
    let dim = union_dim(ctx, "IF", typed.iter().map(|a| &a.ty.dim))?;
    let spans = |b: &TypedExpr| completes(&test.ty.dim, &b.ty.dim, &dim);
    if !branches.iter().any(spans) && test.ty.dim != dim {
        return Err(CompileError::DimensionMismatch(format!(
            "IF ranges over {}, but neither the test with the then-branch nor with the \
             else-branch covers it",
            dims_text(ctx, &dim)
        )));
    }
    Ok(TypedExpr {
        kind: TypedExprKind::Call(FuncId(lazy::IF), typed),
        ty: TypeInfo { value_type, dim },
    })
}

/// A measure reference's type: the measure's categories, kept by `by`,
/// minus `except` and `over`. [`infer`] adds the bare-reference check.
fn infer_ref(ctx: &CompileContext, mid: MeasureId, spec: &DimensionSpec) -> Result<TypedExpr> {
    let measure = ctx
        .measures
        .get(&mid)
        .ok_or(CompileError::UnknownMeasure(mid))?;
    let result: Vec<_> = measure
        .categories
        .iter()
        .copied()
        .filter(|c| spec.by.is_empty() || spec.by.contains(c))
        .filter(|c| !spec.except.contains(c))
        .filter(|c| !spec.over.contains(c))
        .collect();
    Ok(TypedExpr {
        kind: TypedExprKind::Ref(
            mid,
            ResolvedDimSpec {
                by: spec.by.clone(),
                over: spec.over.clone(),
                except: spec.except.clone(),
            },
        ),
        ty: TypeInfo {
            value_type: measure.value_type,
            dim: Dim::of(result),
        },
    })
}

/// Categories an aggregation collapses: the arg ref's `over`, restricted to
/// the measure's own categories (an `OVER` category the measure lacks
/// collapses nothing).
fn aggregation_over(ctx: &CompileContext, arg: &TypedExpr) -> Vec<CategoryId> {
    match &arg.kind {
        TypedExprKind::Ref(mid, spec) => {
            let own = ctx.measures.get(mid).map(|m| &m.categories);
            spec.over
                .iter()
                .copied()
                .filter(|c| own.is_some_and(|o| o.contains(c)))
                .collect()
        }
        _ => Vec::new(),
    }
}

fn binop_result_type(op: BinaryOp, l: &TypedExpr, r: &TypedExpr) -> Result<ValueType> {
    use BinaryOp::*;
    let (lt, rt) = (l.ty.value_type, r.ty.value_type);
    use ValueType::{DateTime as D, Number as N};
    match (op, lt, rt) {
        // Date arithmetic, in days: date ± days is a date, date − date days.
        (Add, D, N) | (Add, N, D) | (Sub, D, N) => return Ok(D),
        (Sub, D, D) => return Ok(N),
        _ => {}
    }
    match op {
        Add | Sub | Mul | Div | Pow => {
            require(
                lt == ValueType::Number && rt == ValueType::Number,
                op,
                "Number",
            )?;
            Ok(ValueType::Number)
        }
        // `&` joins any two values as text.
        Concat => Ok(ValueType::Text),
        And | Or => {
            require(
                lt == ValueType::Boolean && rt == ValueType::Boolean,
                op,
                "Boolean",
            )?;
            Ok(ValueType::Boolean)
        }
        Eq | Ne | Lt | Le | Gt | Ge => {
            require(lt == rt, op, "matching operand types")?;
            Ok(ValueType::Boolean)
        }
    }
}

fn require(ok: bool, op: BinaryOp, want: &str) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(CompileError::TypeMismatch(format!(
            "{op:?} requires {want}"
        )))
    }
}

/// Pass 2: lower a typed expression to a plan.
#[allow(
    clippy::only_used_in_recursion,
    reason = "`ctx` kept in the signature for symmetry and future func-registry lookups"
)]
pub fn build_plan(ctx: &CompileContext, typed: &TypedExpr) -> Result<PlanNode> {
    improv_core_model::grow_stack(|| build_plan_here(ctx, typed))
}

fn build_plan_here(ctx: &CompileContext, typed: &TypedExpr) -> Result<PlanNode> {
    let ty = typed.ty.clone();
    let kind = match &typed.kind {
        TypedExprKind::Literal(v) => PlanNodeKind::Literal(v.clone()),
        TypedExprKind::Ref(mid, _spec) => {
            // A bare ref lowers to its input collection. `infer` already removed
            // any `over` categories from the ref's dim, so a bare ref never
            // self-aggregates here; `Call` emits the Aggregate node.
            PlanNodeKind::InputMeasure(*mid)
        }
        TypedExprKind::UnaryOp(op, e) => PlanNodeKind::MapUnary(*op, Box::new(build_plan(ctx, e)?)),
        TypedExprKind::BinaryOp(op, l, r) => {
            let lp = build_plan(ctx, l)?;
            let rp = build_plan(ctx, r)?;
            // A scalar literal operand broadcasts over the other operand and is
            // folded into the map by the dataflow builder — no Join needed.
            let is_scalar_lit =
                |e: &TypedExpr| matches!(e.kind, TypedExprKind::Literal(_)) && e.ty.dim.is_scalar();
            if l.ty.dim == r.ty.dim || is_scalar_lit(l) || is_scalar_lit(r) {
                PlanNodeKind::MapBinary(*op, Box::new(lp), Box::new(rp))
            } else {
                // Dims differ: insert a Join on the shared (intersection)
                // categories to broadcast the two operands onto the union dim,
                // then map element-wise. The Join carries both operands; each
                // MapBinary child then ranges over the union (result) dim.
                let join_keys: Vec<_> =
                    l.ty.dim
                        .categories
                        .iter()
                        .copied()
                        .filter(|c| r.ty.dim.categories.contains(c))
                        .collect();
                let (lp_aligned, rp_aligned) = split_join(lp, rp, join_keys, &ty);
                PlanNodeKind::MapBinary(*op, Box::new(lp_aligned), Box::new(rp_aligned))
            }
        }
        TypedExprKind::Call(func, args) if func.0 == lazy::IF => {
            let mut plans = args
                .iter()
                .map(|a| build_plan(ctx, a))
                .collect::<Result<Vec<_>>>()?
                .into_iter();
            let test = plans.next().expect("IF has a test");
            let then = plans.next().expect("IF has a then-branch");
            PlanNodeKind::If {
                test: Box::new(test),
                then: Box::new(then),
                otherwise: plans.next().map(Box::new),
            }
        }
        TypedExprKind::Call(func, args) if !is_aggregation(*func) => {
            // Scalar built-in: lower each arg; the dataflow builder aligns
            // multi-arg calls by key (join) and applies the function.
            let arg_plans = args
                .iter()
                .map(|a| build_plan(ctx, a))
                .collect::<Result<Vec<_>>>()?;
            PlanNodeKind::FuncCall {
                func: *func,
                args: arg_plans,
            }
        }
        TypedExprKind::Call(func, _) => return Err(CompileError::UnknownFunction(*func)),
        TypedExprKind::Aggregate {
            func,
            inputs,
            params,
            over,
            pred,
            window,
            into,
        } => {
            let per_item = functions::by_id(*func).is_some_and(|d| d.kind == Kind::PerItem);
            let group_by = if !into.is_empty() {
                // The landing categories are added back per result.
                ty.dim
                    .categories
                    .iter()
                    .copied()
                    .filter(|c| !into.contains(c))
                    .collect()
            } else if window.is_some() || per_item {
                // The reduced category is kept in the result but grouped
                // across.
                ty.dim
                    .categories
                    .iter()
                    .copied()
                    .filter(|c| !over.contains(c))
                    .collect()
            } else {
                ty.dim.categories.clone()
            };
            PlanNodeKind::Aggregate {
                inputs: inputs
                    .iter()
                    .map(|a| build_plan(ctx, a))
                    .collect::<Result<_>>()?,
                params: params
                    .iter()
                    .map(|a| build_plan(ctx, a))
                    .collect::<Result<_>>()?,
                pred: pred
                    .as_ref()
                    .map(|p| build_plan(ctx, p).map(Box::new))
                    .transpose()?,
                group_by,
                func: *func,
                order: over.iter().map(|c| (*c, ctx.items_of(*c))).collect(),
                window: *window,
                per_item,
                into: into.iter().map(|k| (*k, ctx.items_of(*k))).collect(),
                flat: false,
                ties: inputs.iter().any(|i| leaves_out(ctx, i)),
            }
        }
        TypedExprKind::Items(c, vals) => PlanNodeKind::Items(*c, vals.clone()),
        TypedExprKind::Coalesce { args, grid } => PlanNodeKind::Coalesce {
            args: args
                .iter()
                .map(|a| build_plan(ctx, a))
                .collect::<Result<_>>()?,
            grid: grid.clone(),
        },
        TypedExprKind::Remap { input, maps } => PlanNodeKind::Remap {
            input: Box::new(build_plan(ctx, input)?),
            maps: maps.clone(),
        },
        TypedExprKind::Plan(p) => return Ok((**p).clone()),
        TypedExprKind::Shift {
            input,
            cat,
            offset,
            default,
        } => PlanNodeKind::Shift {
            input: Box::new(build_plan(ctx, input)?),
            cat: *cat,
            offset: *offset,
            order: ctx.items_of(*cat),
            default: default
                .as_ref()
                .map(|d| build_plan(ctx, d).map(Box::new))
                .transpose()?,
        },
    };
    Ok(PlanNode { kind, ty })
}

/// Build the aligned operand pair for a dimension-broadcasting MapBinary: a
/// `Join` node (aligned to the union dim) is the left operand; the right
/// operand references the same join by carrying the right side. Both children
/// carry the union `TypeInfo` so downstream sees a single aligned collection.
fn split_join(
    lp: PlanNode,
    rp: PlanNode,
    join_keys: Vec<improv_core_model::CategoryId>,
    union_ty: &TypeInfo,
) -> (PlanNode, PlanNode) {
    let right_leaf = rp.clone();
    let join = PlanNode {
        kind: PlanNodeKind::Join {
            left: Box::new(lp),
            right: Box::new(rp),
            join_keys,
        },
        ty: union_ty.clone(),
    };
    (join, right_leaf)
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use improv_core_model::{CategoryId, DimensionSpec, ItemId, MeasureKind, Name, Value};

    const TIME: CategoryId = CategoryId(1);
    const PRODUCT: CategoryId = CategoryId(2);
    const REGION: CategoryId = CategoryId(3);
    const PRICE: MeasureId = MeasureId(100); // over [Product]
    const QTY: MeasureId = MeasureId(101); // over [Time, Product]
    const HEADCOUNT: MeasureId = MeasureId(102); // over [Region]

    fn num_measure(id: MeasureId, name: &str, cats: Vec<CategoryId>) -> Measure {
        Measure {
            id,
            name: Name(name.into()),
            value_type: ValueType::Number,
            categories: cats,
            kind: MeasureKind::Input,
            description: None,
            format: None,
        }
    }

    fn fixture() -> HashMap<MeasureId, Measure> {
        let mut m = HashMap::new();
        m.insert(PRICE, num_measure(PRICE, "Price", vec![PRODUCT]));
        m.insert(QTY, num_measure(QTY, "Quantity", vec![TIME, PRODUCT]));
        m.insert(HEADCOUNT, num_measure(HEADCOUNT, "Headcount", vec![REGION]));
        m
    }

    fn refr(id: MeasureId) -> Expr {
        Expr::Ref(id, DimensionSpec::default())
    }

    // 1. Revenue = Price[Product] * Quantity[Time,Product]
    #[test]
    fn revenue_mul_infers_union_dim_and_joins() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        let expr = Expr::BinaryOp(BinaryOp::Mul, Box::new(refr(PRICE)), Box::new(refr(QTY)));

        let typed = infer(&ctx, MeasureId(200), &expr).expect("infer");
        assert_eq!(typed.ty.value_type, ValueType::Number);
        assert_eq!(typed.ty.dim, Dim::of(vec![TIME, PRODUCT]), "union dim");

        let plan = build_plan(&ctx, &typed).expect("plan");
        match plan.kind {
            PlanNodeKind::MapBinary(BinaryOp::Mul, left, _right) => match left.kind {
                PlanNodeKind::Join { join_keys, .. } => {
                    assert_eq!(join_keys, vec![PRODUCT], "join on shared Product");
                }
                other => panic!("expected Join feeding MapBinary, got {other:?}"),
            },
            other => panic!("expected MapBinary(Mul), got {other:?}"),
        }
    }

    // 2. Disjoint dims (Product-only vs Region-only), neither a subset -> error.
    #[test]
    fn disjoint_dims_error() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        let expr = Expr::BinaryOp(
            BinaryOp::Add,
            Box::new(refr(PRICE)),     // [Product]
            Box::new(refr(HEADCOUNT)), // [Region]
        );
        let err = infer(&ctx, MeasureId(200), &expr).unwrap_err();
        assert!(matches!(err, CompileError::DimensionMismatch(_)), "{err:?}");
    }

    // 3. SUM(Revenue OVER Time): {Time,Product} -> {Product}, Aggregate plan.
    #[test]
    fn sum_over_time_reduces_dim() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        // Quantity ref aggregating OVER Time.
        let arg = Expr::Ref(
            QTY,
            DimensionSpec {
                over: vec![TIME],
                ..Default::default()
            },
        );
        let expr = Expr::Call(FuncId(1), vec![arg]); // SUM

        let typed = infer(&ctx, MeasureId(200), &expr).expect("infer");
        assert_eq!(typed.ty.dim, Dim::of(vec![PRODUCT]), "Time collapsed");

        let plan = build_plan(&ctx, &typed).expect("plan");
        match plan.kind {
            PlanNodeKind::Aggregate { group_by, func, .. } => {
                assert_eq!(group_by, vec![PRODUCT]);
                assert_eq!(func, FuncId(1));
            }
            other => panic!("expected Aggregate, got {other:?}"),
        }
    }

    // 3b. A bare `Quantity[Product]` would leave Time in the cells but not in
    // the type, so it is refused; a list naming every category is fine, and
    // inside an aggregation the list's left-out categories are collapsed.
    #[test]
    fn by_list_must_not_drop_categories_outside_an_aggregation() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        let by = |cats: Vec<CategoryId>| {
            Expr::Ref(
                QTY,
                DimensionSpec {
                    by: cats,
                    ..Default::default()
                },
            )
        };
        let err = infer(&ctx, MeasureId(200), &by(vec![PRODUCT])).unwrap_err();
        match err {
            CompileError::DimensionMismatch(msg) => {
                assert!(msg.contains("SUM(Quantity OVER"), "{msg}")
            }
            other => panic!("expected DimensionMismatch, got {other:?}"),
        }
        let full = infer(&ctx, MeasureId(200), &by(vec![TIME, PRODUCT])).expect("full list");
        assert_eq!(full.ty.dim, Dim::of(vec![TIME, PRODUCT]));
        let agg = Expr::Call(
            FuncId(1),
            vec![Expr::Ref(
                QTY,
                DimensionSpec {
                    by: vec![PRODUCT],
                    over: vec![TIME],
                    except: vec![],
                },
            )],
        );
        let typed = infer(&ctx, MeasureId(200), &agg).expect("aggregated");
        assert_eq!(typed.ty.dim, Dim::of(vec![PRODUCT]));
    }

    // 4. Unknown measure ref errors with UnknownMeasure.
    #[test]
    fn unknown_measure_errors() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        let err = infer(&ctx, MeasureId(200), &refr(MeasureId(999))).unwrap_err();
        assert_eq!(err, CompileError::UnknownMeasure(MeasureId(999)));
    }

    // Extra coverage: literal, unary Neg, type mismatch, unknown func,
    // compile_formula end-to-end.
    #[test]
    fn literal_and_unary_and_type_errors() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);

        let lit = infer(&ctx, MeasureId(200), &Expr::Literal(Value::Number(3.0))).unwrap();
        assert_eq!(lit.ty.value_type, ValueType::Number);
        assert!(lit.ty.dim.is_scalar());
        assert!(matches!(
            build_plan(&ctx, &lit).unwrap().kind,
            PlanNodeKind::Literal(Value::Number(_))
        ));

        let neg = Expr::UnaryOp(UnaryOp::Neg, Box::new(refr(PRICE)));
        let t = infer(&ctx, MeasureId(200), &neg).unwrap();
        assert_eq!(t.ty.dim, Dim::of(vec![PRODUCT]));
        assert!(matches!(
            build_plan(&ctx, &t).unwrap().kind,
            PlanNodeKind::MapUnary(UnaryOp::Neg, _)
        ));

        // Not on a Number -> type mismatch.
        let bad = Expr::UnaryOp(UnaryOp::Not, Box::new(refr(PRICE)));
        assert!(matches!(
            infer(&ctx, MeasureId(200), &bad),
            Err(CompileError::TypeMismatch(_))
        ));

        // Unknown function id.
        let uf = Expr::Call(FuncId(999), vec![refr(PRICE)]);
        assert_eq!(
            infer(&ctx, MeasureId(200), &uf),
            Err(CompileError::UnknownFunction(FuncId(999)))
        );

        // End-to-end through compile_formula.
        let f = Formula::new(Expr::BinaryOp(
            BinaryOp::Mul,
            Box::new(refr(PRICE)),
            Box::new(refr(QTY)),
        ));
        let plan = compile_formula(&ctx, MeasureId(200), &f).unwrap();
        assert!(matches!(
            plan.kind,
            PlanNodeKind::MapBinary(BinaryOp::Mul, ..)
        ));
    }

    // Scalar FuncCall: ABS(Price) types as Number with the arg's dim and
    // lowers to PlanNodeKind::FuncCall.
    #[test]
    fn scalar_abs_infers_and_lowers() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        let expr = Expr::Call(FuncId(10), vec![refr(PRICE)]); // ABS(Price[Product])

        let typed = infer(&ctx, MeasureId(200), &expr).expect("infer");
        assert_eq!(typed.ty.value_type, ValueType::Number);
        assert_eq!(typed.ty.dim, Dim::of(vec![PRODUCT]), "dim follows the arg");

        let plan = build_plan(&ctx, &typed).expect("plan");
        match plan.kind {
            PlanNodeKind::FuncCall { func, args } => {
                assert_eq!(func, FuncId(10));
                assert_eq!(args.len(), 1);
                assert!(matches!(args[0].kind, PlanNodeKind::InputMeasure(PRICE)));
            }
            other => panic!("expected FuncCall, got {other:?}"),
        }
    }

    // 2-arg scalar MIN2 unions dims; wrong-arity and wrong-type error.
    #[test]
    fn scalar_min2_union_dim_and_errors() {
        let measures = fixture();
        let ctx = CompileContext::new(&measures);
        // MIN2(Price[Product], Quantity[Time,Product]) -> [Time,Product]
        let ok = Expr::Call(FuncId(20), vec![refr(PRICE), refr(QTY)]);
        let typed = infer(&ctx, MeasureId(200), &ok).expect("infer");
        assert_eq!(typed.ty.dim, Dim::of(vec![TIME, PRODUCT]), "union dim");

        // Wrong arity: ABS with 2 args.
        let bad_arity = Expr::Call(FuncId(10), vec![refr(PRICE), refr(QTY)]);
        assert!(matches!(
            infer(&ctx, MeasureId(200), &bad_arity),
            Err(CompileError::Unsupported(_))
        ));

        // Wrong type: ABS of a comparison (Boolean) result.
        let cmp = Expr::BinaryOp(
            BinaryOp::Gt,
            Box::new(refr(PRICE)),
            Box::new(Expr::Literal(Value::Number(1.0))),
        );
        let bad_type = Expr::Call(FuncId(10), vec![cmp]);
        assert!(matches!(
            infer(&ctx, MeasureId(200), &bad_type),
            Err(CompileError::TypeMismatch(_))
        ));

        // Unknown function id (in no registry entry).
        let unknown = Expr::Call(FuncId(999), vec![refr(PRICE)]);
        assert_eq!(
            infer(&ctx, MeasureId(200), &unknown),
            Err(CompileError::UnknownFunction(FuncId(999)))
        );
    }

    fn with_flag() -> (HashMap<MeasureId, Measure>, MeasureId) {
        let mut measures = fixture();
        let flag = MeasureId(103);
        measures.insert(
            flag,
            Measure {
                value_type: ValueType::Boolean,
                ..num_measure(flag, "Flag", vec![PRODUCT])
            },
        );
        (measures, flag)
    }

    fn bin(op: BinaryOp, l: Expr, r: Expr) -> Expr {
        Expr::BinaryOp(op, Box::new(l), Box::new(r))
    }

    /// A model over Time×Product with items, for the positional forms.
    fn model_with_items() -> improv_core_model::Model {
        let mut m = improv_core_model::Model::new();
        m.add_category(TIME, "Time");
        m.add_category(PRODUCT, "Product");
        m.add_category(REGION, "Region");
        m.add_item(ItemId(10), TIME, "2025");
        m.add_item(ItemId(11), TIME, "2026");
        m.add_item(ItemId(20), PRODUCT, "A");
        for (id, meas) in fixture() {
            m.measures.insert(id, meas);
        }
        m
    }

    fn parse(m: &improv_core_model::Model, text: &str) -> Expr {
        improv_core_model::parse_expr(m, text).unwrap().expr
    }

    /// The dimensional functions' and general aggregations' compile rules.
    #[test]
    fn dimensional_and_aggregate_rules() {
        let m = model_with_items();
        let ctx = CompileContext::for_model(&m);
        let ty = |t: &str| infer(&ctx, MeasureId(200), &parse(&m, t));
        assert_eq!(ty("POSITION(Time)").unwrap().ty.dim, Dim::of(vec![TIME]));
        assert_eq!(ty("@ID(Time)").unwrap().ty.value_type, ValueType::Text);
        assert_eq!(ty("@ITEMCOUNT(Time)").unwrap().ty.dim, Dim::scalar());
        // PREV: the value must range over the category; n whole; default typed.
        assert!(matches!(
            ty("PREV(Price, Time)"),
            Err(CompileError::DimensionMismatch(_))
        ));
        assert!(matches!(
            ty("PREV(Quantity, Time, 1.5)"),
            Err(CompileError::Unsupported(_))
        ));
        assert!(matches!(
            ty("PREV(Quantity, Time, Price)"),
            Err(CompileError::Unsupported(_))
        ));
        assert!(ty("PREV(Quantity, Time, -1)").is_ok());
        assert!(matches!(
            ty("PREV(Quantity, Time, 1, \"x\")"),
            Err(CompileError::TypeMismatch(_))
        ));
        assert!(ty("PREV(Quantity, Time, 1, NA())").is_ok());
        assert!(matches!(
            ty("PREV(Price + Quantity * 0, Time, 1, Headcount)"),
            Err(CompileError::DimensionMismatch(_))
        ));
        // A category used as a value.
        assert!(matches!(
            infer(&ctx, MeasureId(200), &Expr::Category(TIME)),
            Err(CompileError::TypeMismatch(_))
        ));
        // Without the model's categories, the positional forms refuse.
        let bare = CompileContext::new(&m.measures);
        assert!(matches!(
            infer(&bare, MeasureId(200), &parse(&m, "POSITION(Time)")),
            Err(CompileError::Unsupported(_))
        ));
        // Aggregations: WHERE must be boolean and within the measure's
        // categories; a window takes one category; parameters stay within the
        // kept categories; reduced arguments share their categories.
        assert!(matches!(
            ty("SUM(Quantity OVER Time WHERE Quantity)"),
            Err(CompileError::TypeMismatch(_))
        ));
        assert!(matches!(
            ty("SUM(Quantity OVER Time WHERE Headcount > 1)"),
            Err(CompileError::DimensionMismatch(_))
        ));
        let w = Expr::Call(
            FuncId(1),
            vec![
                Expr::Ref(
                    QTY,
                    DimensionSpec {
                        over: vec![TIME, PRODUCT],
                        ..Default::default()
                    },
                ),
                Expr::Call(
                    functions::WINDOW,
                    vec![Expr::Literal(improv_core_model::Value::Number(0.0)); 2],
                ),
            ],
        );
        assert!(matches!(
            infer(&ctx, MeasureId(200), &w),
            Err(CompileError::Unsupported(_))
        ));
        let bad_bound = Expr::Call(
            FuncId(1),
            vec![
                Expr::Ref(
                    QTY,
                    DimensionSpec {
                        over: vec![TIME],
                        ..Default::default()
                    },
                ),
                Expr::Call(functions::WINDOW, vec![lit(0.5), lit(0.0)]),
            ],
        );
        assert!(matches!(
            infer(&ctx, MeasureId(200), &bad_bound),
            Err(CompileError::Unsupported(_))
        ));
        assert!(matches!(
            ty("TEXTJOIN(@ITEM(Time), TRUE, Quantity OVER Time)"),
            Err(CompileError::DimensionMismatch(_))
        ));
        // TEXTJOIN's text parameter must be text.
        assert!(matches!(
            ty("TEXTJOIN(1, TRUE, Quantity OVER Time)"),
            Err(CompileError::TypeMismatch(_))
        ));
        // An aggregation with too many arguments (built by hand: the parser
        // refuses it already), and a reduced argument that is not a reference.
        let extra = Expr::Call(
            FuncId(906),
            vec![
                Expr::Ref(
                    QTY,
                    DimensionSpec {
                        over: vec![TIME],
                        ..Default::default()
                    },
                ),
                lit(1.0),
            ],
        );
        assert!(matches!(
            infer(&ctx, MeasureId(200), &extra),
            Err(CompileError::Unsupported(_))
        ));
        let not_ref = Expr::Call(FuncId(906), vec![lit(1.0)]);
        assert!(matches!(
            infer(&ctx, MeasureId(200), &not_ref),
            Err(CompileError::Unsupported(_))
        ));
        // Reduced arguments with different categories (two-measure case).
        let two = Expr::Call(
            FuncId(906),
            vec![Expr::Ref(
                QTY,
                DimensionSpec {
                    over: vec![TIME],
                    ..Default::default()
                },
            )],
        );
        assert!(infer(&ctx, MeasureId(200), &two).is_ok());
        // The window and WHERE lower into the plan.
        let t = ty("SUM(Quantity OVER Time[FIRST..LAST] WHERE Quantity > 0)").unwrap();
        assert_eq!(t.ty.dim, Dim::of(vec![TIME, PRODUCT]));
        let plan = build_plan(&ctx, &t).unwrap();
        assert!(matches!(
            plan.kind,
            PlanNodeKind::Aggregate {
                window: Some(_),
                pred: Some(_),
                ..
            }
        ));
        let t = ty("Quantity - PREV(Quantity, Time, 1, 0)").unwrap();
        assert!(build_plan(&ctx, &t).is_ok());
    }

    /// Recurrence shapes: valid ones compile to a scan; the rest explain why
    /// not.
    #[test]
    fn recurrence_rules() {
        let mut m = model_with_items();
        let bal = MeasureId(300);
        m.add_measure(num_measure(bal, "Bal", vec![TIME, PRODUCT]));
        m.add_measure(num_measure(MeasureId(301), "Flag", vec![TIME, PRODUCT]));
        m.measures.get_mut(&MeasureId(301)).unwrap().value_type = ValueType::Boolean;
        let compile = |m: &improv_core_model::Model, t: &str| {
            let e = parse(m, t);
            compile_formula(&CompileContext::for_model(m), bal, &Formula::new(e))
        };
        let ok = compile(&m, "PREV(Bal, Time, 1, Price) + Quantity").unwrap();
        assert!(matches!(ok.kind, PlanNodeKind::Recurrence { .. }));
        assert!(compile(&m, "PREV(Bal, Time) + PREV(Bal, Time, 2, 0) + Quantity").is_ok());
        for (text, why) in [
            ("Bal + 1", "only PREV"),
            ("PREV(Bal, Time, 0) + Quantity", "whole number of items"),
            (
                "PREV(Bal, Time, 1, Bal) + Quantity",
                "default must not refer",
            ),
            (
                "PREV(Bal, Time) + PREV(Bal, Product) + Quantity",
                "same category",
            ),
            (
                "PREV(Bal, Time) + SUM(Quantity OVER Time)",
                "must be scalar",
            ),
            (
                "PREV(Bal, Time, 1, SUM(Price OVER Product)) + Quantity",
                "default must be scalar",
            ),
            ("PREV(Bal, Time) + Price", "together range over"),
            ("PREV(Bal, Time) + Headcount", "dimension mismatch"),
        ] {
            let e = compile(&m, text).unwrap_err().to_string();
            assert!(e.contains(why), "{text}: {e}");
        }
        let e = compile(&m, "IF(Flag, PREV(Bal, Time), 1 > 0)").unwrap_err();
        assert!(matches!(e, CompileError::TypeMismatch(_)), "{e:?}");
        // PREV along a category the measure lacks.
        let mut r = m.clone();
        r.measures.get_mut(&bal).unwrap().categories = vec![TIME];
        r.measures.get_mut(&QTY).unwrap();
        let e = compile_formula(
            &CompileContext::for_model(&r),
            bal,
            &Formula::new(parse(&r, "PREV(Bal, Product) + 1")),
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("own categories"), "{e}");
        // derived_shape: a recurrence takes its inputs' categories and the
        // type that compiles; a plain formula the engine's.
        let f = Formula::new(parse(&m, "PREV(Bal, Time, 1, 0) + Quantity"));
        let mut fresh = m.clone();
        fresh.measures.remove(&bal);
        let pm = fresh.with_provisional(bal, "Bal");
        let f2 = Formula::new(parse(&pm, "PREV(Bal, Time, 1, 0) + Quantity"));
        assert_eq!(
            derived_shape(&fresh, bal, "Bal", &f2).unwrap(),
            (ValueType::Number, vec![TIME, PRODUCT])
        );
        let g = Formula::new(parse(&m, "@ITEM(Time)"));
        assert_eq!(
            derived_shape(&m, MeasureId(400), "G", &g).unwrap(),
            (ValueType::Text, vec![TIME])
        );
        let _ = f;
        let bad = Formula::new(parse(&pm, "PREV(Bal, Time, 1, \"x\") & Bal"));
        assert!(derived_shape(&fresh, bal, "Bal", &bad).is_err());
    }

    /// Dimension errors name the measures and categories and say why, never
    /// raw ids.
    #[test]
    fn dimension_errors_are_readable() {
        let m = model_with_items();
        let ctx = CompileContext::for_model(&m);
        for (text, want) in [
            ("Headcount + Price", "share no category"),
            (
                "ROUND(Headcount, Price)",
                "not broadcastable: one ranges over",
            ),
            ("CORREL(Price, Headcount OVER Time)", "but one ranges over"),
        ] {
            let e = infer(&ctx, MeasureId(200), &parse(&m, text))
                .unwrap_err()
                .to_string();
            assert!(e.contains(want), "{text}: {e}");
            assert!(!e.contains("CategoryId("), "{text}: {e}");
        }
    }

    /// A fold's compile rules.
    #[test]
    fn fold_rules() {
        let m = model_with_items();
        let ctx = CompileContext::for_model(&m);
        let ty = |t: &str| infer(&ctx, MeasureId(200), &parse(&m, t));
        assert_eq!(
            ty("SCAN(0, Quantity OVER Time, LAMBDA(a, v, a + v))")
                .unwrap()
                .ty
                .dim,
            Dim::of(vec![TIME, PRODUCT])
        );
        assert_eq!(
            ty("REDUCE(0, Quantity OVER Time, LAMBDA(a, v, a + v))")
                .unwrap()
                .ty
                .dim,
            Dim::of(vec![PRODUCT])
        );
        for (text, why) in [
            (
                "SCAN(0, Price OVER Time, LAMBDA(a, v, a + v))",
                "does not range over",
            ),
            (
                "SCAN(\"x\", Quantity OVER Time, LAMBDA(a, v, v))",
                "starts as",
            ),
            (
                "SCAN(0, Quantity OVER Time, LAMBDA(a, v, a + SUM(Price OVER Product)))",
                "must be scalar",
            ),
            (
                "SCAN(SUM(Price OVER Product), Quantity OVER Time, LAMBDA(a, v, a))",
                "initial value must be scalar",
            ),
            (
                "SCAN(0, Quantity OVER Time, LAMBDA(a, v, a + Headcount))",
                "dimension mismatch",
            ),
        ] {
            let e = ty(text).unwrap_err().to_string();
            assert!(e.contains(why), "{text}: {e}");
        }
        let bad = Expr::Call(FuncId(911), vec![lit(0.0)]);
        assert!(matches!(
            infer(&ctx, MeasureId(200), &bad),
            Err(CompileError::Unsupported(_))
        ));
    }

    /// Date arithmetic types: date ± number is a date, date − date a number,
    /// anything else with a date an error.
    #[test]
    fn date_arithmetic_types() {
        let mut measures = fixture();
        let when = MeasureId(110);
        measures.insert(
            when,
            Measure {
                value_type: ValueType::DateTime,
                ..num_measure(when, "When", vec![PRODUCT])
            },
        );
        let ctx = CompileContext::new(&measures);
        let ty = |e: &Expr| infer(&ctx, MeasureId(200), e).map(|t| t.ty.value_type);
        assert_eq!(
            ty(&bin(BinaryOp::Add, refr(when), lit(1.0))),
            Ok(ValueType::DateTime)
        );
        assert_eq!(
            ty(&bin(BinaryOp::Add, lit(1.0), refr(when))),
            Ok(ValueType::DateTime)
        );
        assert_eq!(
            ty(&bin(BinaryOp::Sub, refr(when), lit(1.0))),
            Ok(ValueType::DateTime)
        );
        assert_eq!(
            ty(&bin(BinaryOp::Sub, refr(when), refr(when))),
            Ok(ValueType::Number)
        );
        assert!(ty(&bin(BinaryOp::Mul, refr(when), lit(2.0))).is_err());
        assert!(ty(&bin(BinaryOp::Sub, lit(1.0), refr(when))).is_err());
    }

    /// IF's type and dimension rules, and the lazy desugarings' arity rules.
    #[test]
    fn if_family_type_and_dimension_rules() {
        let (measures, flag) = with_flag();
        let ctx = CompileContext::new(&measures);
        let infer_ = |e: &Expr| infer(&ctx, MeasureId(200), e);
        let call = |id: u32, args: Vec<Expr>| Expr::Call(FuncId(id), args);
        let na = || call(53, vec![]);
        let text = |s: &str| Expr::Literal(Value::Text(s.into()));
        // The test must be Boolean; NA() as a test is accepted (it errors).
        assert!(matches!(
            infer_(&call(30, vec![refr(PRICE), lit(1.0)])),
            Err(CompileError::TypeMismatch(_))
        ));
        assert!(infer_(&call(30, vec![na(), lit(1.0)])).is_ok());
        // Branches unify; an error-only branch takes the other's type.
        assert!(matches!(
            infer_(&call(30, vec![refr(flag), lit(1.0), text("x")])),
            Err(CompileError::TypeMismatch(_))
        ));
        let t = infer_(&call(30, vec![refr(flag), na(), text("x")])).unwrap();
        assert_eq!(t.ty.value_type, ValueType::Text);
        let t = infer_(&call(30, vec![refr(flag), text("x"), na()])).unwrap();
        assert_eq!(t.ty.value_type, ValueType::Text);
        // Spanning: Flag over Product, Quantity over Time×Product spans via
        // either branch; Headcount over Region cannot broadcast at all.
        let t = infer_(&call(30, vec![refr(flag), lit(0.0), refr(QTY)])).unwrap();
        assert_eq!(t.ty.dim, Dim::of(vec![TIME, PRODUCT]));
        let plan = build_plan(&ctx, &t).unwrap();
        assert!(matches!(plan.kind, PlanNodeKind::If { .. }));
        let t = infer_(&call(30, vec![refr(flag), refr(QTY), lit(0.0)])).unwrap();
        assert_eq!(t.ty.dim, Dim::of(vec![TIME, PRODUCT]));
        assert!(matches!(
            infer_(&call(30, vec![refr(flag), refr(HEADCOUNT), lit(0.0)])),
            Err(CompileError::DimensionMismatch(_))
        ));
        // A test over Time with branches over Time×Product and
        // Time×Product×Region spans through the wider (else) branch.
        let mut m2 = measures.clone();
        let wide = MeasureId(105);
        m2.insert(wide, num_measure(wide, "W", vec![TIME, PRODUCT, REGION]));
        let tflag = MeasureId(106);
        m2.insert(
            tflag,
            Measure {
                value_type: ValueType::Boolean,
                ..num_measure(tflag, "TF", vec![TIME])
            },
        );
        let ctx2 = CompileContext::new(&m2);
        let e = call(30, vec![refr(tflag), refr(QTY), refr(wide)]);
        let t = infer(&ctx2, MeasureId(200), &e).unwrap();
        assert_eq!(t.ty.dim, Dim::of(vec![TIME, PRODUCT, REGION]));
        // IFS needs pairs; SWITCH with and without a default; arity errors.
        assert!(matches!(
            infer_(&call(31, vec![refr(flag), lit(1.0), refr(flag)])),
            Err(CompileError::Unsupported(_))
        ));
        assert!(infer_(&call(32, vec![refr(PRICE), lit(1.0), text("a"), text("z")])).is_ok());
        assert!(infer_(&call(32, vec![refr(PRICE), lit(1.0), text("a")])).is_ok());
        assert!(matches!(
            infer_(&call(312, vec![refr(PRICE)])),
            Err(CompileError::Unsupported(_))
        ));
        assert_eq!(
            infer_(&call(999, vec![])),
            Err(CompileError::UnknownFunction(FuncId(999)))
        );
        // A Text argument where a number is wanted; an error-only argument fits.
        assert!(matches!(
            infer_(&call(10, vec![text("x")])),
            Err(CompileError::TypeMismatch(_))
        ));
        assert!(infer_(&call(10, vec![na()])).is_ok());
        assert!(matches!(
            infer_(&call(22, vec![refr(PRICE), refr(HEADCOUNT)])),
            Err(CompileError::DimensionMismatch(_))
        ));
        // desugar_lazy on a non-lazy id.
        assert_eq!(
            desugar_lazy(FuncId(10), &[]),
            Err(CompileError::UnknownFunction(FuncId(10)))
        );
        // NOT on a number.
        assert!(matches!(
            infer_(&Expr::UnaryOp(UnaryOp::Not, Box::new(refr(PRICE)))),
            Err(CompileError::TypeMismatch(_))
        ));
    }

    fn lit(n: f64) -> Expr {
        Expr::Literal(Value::Number(n))
    }

    #[test]
    fn infer_rejects_ill_typed_and_unbroadcastable_exprs() {
        let (measures, flag) = with_flag();
        let ctx = CompileContext::new(&measures);
        let err = |e: &Expr| infer(&ctx, MeasureId(200), e).unwrap_err();
        let msg = |e: &Expr| err(e).to_string();

        let e = Expr::Literal(Value::Error(improv_core_model::ValueError::new(
            improv_core_model::ValueErrorKind::DivisionByZero,
        )));
        assert!(msg(&e).contains("error literal"));
        // Arithmetic needs Numbers; logic needs Booleans.
        assert!(msg(&bin(BinaryOp::Add, refr(flag), lit(1.0))).contains("requires Number"));
        assert!(msg(&bin(BinaryOp::And, refr(flag), refr(PRICE))).contains("requires Boolean"));
        assert!(msg(&bin(BinaryOp::Or, refr(PRICE), refr(flag))).contains("requires Boolean"));
        // Scalar call: a bad arg propagates; disjoint dims don't broadcast.
        assert_eq!(
            err(&Expr::Call(FuncId(10), vec![refr(MeasureId(999))])),
            CompileError::UnknownMeasure(MeasureId(999))
        );
        assert!(matches!(
            err(&Expr::Call(FuncId(20), vec![refr(PRICE), refr(HEADCOUNT)])),
            CompileError::DimensionMismatch(_)
        ));
        // Aggregations take their registry arity, of measure references.
        assert!(msg(&Expr::Call(FuncId(1), vec![refr(PRICE), refr(PRICE)])).contains("expects"));
        assert!(msg(&Expr::Call(FuncId(1), vec![refr(flag)])).contains("must be Number"));
        // AND(flag OVER …) takes booleans; SUM(flag, …) does not.
        assert!(msg(&Expr::Call(FuncId(22), vec![refr(flag)]))
            .contains("SUM argument 1 must be Number"));
    }

    #[test]
    fn infer_accepts_logic_broadcast_calls_and_folds_literals() {
        let (measures, flag) = with_flag();
        let ctx = CompileContext::new(&measures);
        let ok = |e: &Expr| infer(&ctx, MeasureId(200), e).unwrap();

        let t = ok(&bin(BinaryOp::And, refr(flag), refr(flag)));
        assert_eq!(t.ty.value_type, ValueType::Boolean);
        // MIN2(Quantity[Time,Product], Price[Product]) broadcasts to the union.
        let t = ok(&Expr::Call(FuncId(20), vec![refr(QTY), refr(PRICE)]));
        assert_eq!(t.ty.dim, Dim::of(vec![TIME, PRODUCT]));
        // An aggregation reduces measure references only.
        let e = infer(
            &ctx,
            MeasureId(200),
            &Expr::Call(FuncId(1), vec![bin(BinaryOp::Mul, refr(PRICE), lit(2.0))]),
        );
        assert!(matches!(e, Err(CompileError::Unsupported(_))));
        // Without OVER, nothing collapses (each cell is its own group).
        let t = infer(
            &ctx,
            MeasureId(200),
            &Expr::Call(FuncId(1), vec![refr(PRICE)]),
        )
        .unwrap();
        assert_eq!(t.ty.dim, Dim::of(vec![PRODUCT]));
        // A scalar literal on the left folds into the map: no Join.
        let typed = ok(&bin(BinaryOp::Mul, lit(2.0), refr(QTY)));
        match build_plan(&ctx, &typed).unwrap().kind {
            PlanNodeKind::MapBinary(BinaryOp::Mul, l, r) => {
                assert!(matches!(l.kind, PlanNodeKind::Literal(_)));
                assert_eq!(r.kind, PlanNodeKind::InputMeasure(QTY));
            }
            other => panic!("expected MapBinary, got {other:?}"),
        }
    }

    /// A formula's new shape reaches every formula that reads it, however far
    /// and in one pass, and stops where nothing changes. A reader of two
    /// measures sees both new shapes at once.
    #[test]
    fn reshape_reaches_every_reader() {
        let mut m = improv_core_model::Model::new();
        for (c, name) in [(TIME, "Time"), (PRODUCT, "Product")] {
            m.add_category(c, name);
            m.add_item(ItemId(c.0 * 10), c, format!("{name}1"));
        }
        m.add_measure(num_measure(QTY, "Quantity", vec![TIME, PRODUCT]));
        let define = |m: &mut improv_core_model::Model, id: u32, text: &str| {
            let name = text.split(" = ").next().unwrap();
            let f = improv_core_model::parse_formula(m, text).unwrap();
            let id = MeasureId(id);
            let had = m.measures.get(&id).cloned();
            let (value_type, categories) = match had {
                Some(old) => (old.value_type, old.categories),
                None => derived_shape(m, id, name, &f.formula).unwrap(),
            };
            m.add_measure(Measure {
                value_type,
                kind: MeasureKind::Derived(f.formula),
                ..num_measure(id, name, categories)
            });
        };
        // The readers have lower ids than what they read.
        define(&mut m, 210, "Base = Quantity * 2");
        define(&mut m, 209, "Same = Quantity + 1");
        define(&mut m, 208, "Far = Base + 1");
        define(&mut m, 207, "Both = COALESCE(Base, Far)");
        define(&mut m, 206, "Down = SUM(Same OVER Time)");
        let shape = |m: &improv_core_model::Model, id: u32| {
            let m = &m.measures[&MeasureId(id)];
            (m.value_type, m.categories.clone())
        };
        let (number, both) = (ValueType::Number, vec![TIME, PRODUCT]);
        assert_eq!(shape(&m, 207), (number, both.clone()));

        define(&mut m, 210, "Base = SUM(Quantity OVER Time)");
        assert_eq!(shape(&m, 210), (number, both.clone()), "not yet");
        reshape(&mut m, MeasureId(210)).unwrap();
        for id in [210, 208, 207] {
            assert_eq!(shape(&m, id), (number, vec![PRODUCT]), "{id}");
        }
        assert_eq!(shape(&m, 209), (number, both.clone()));
        assert_eq!(shape(&m, 206), (number, vec![PRODUCT]));

        // Another type: `Both` compiles only once both of its arguments have it.
        define(&mut m, 208, "Far = Base");
        reshape(&mut m, MeasureId(208)).unwrap();
        define(&mut m, 210, "Base = Quantity > 60");
        reshape(&mut m, MeasureId(210)).unwrap();
        for id in [210, 208, 207] {
            assert_eq!(shape(&m, id), (ValueType::Boolean, both.clone()), "{id}");
        }

        // A reader that breaks is named, and switched off it is in nobody's way.
        define(&mut m, 208, "Far = Base + 1");
        let e = reshape(&mut m, MeasureId(208)).unwrap_err();
        assert!(e.contains("Add requires Number"), "{e}");
        define(&mut m, 210, "Base = Quantity");
        reshape(&mut m, MeasureId(210)).unwrap();
        define(&mut m, 210, "Base = Quantity > 60");
        let e = reshape(&mut m, MeasureId(210)).unwrap_err();
        assert!(e.starts_with("Far: "), "{e}");
        let far = m.measures.get_mut(&MeasureId(208)).unwrap();
        far.description = Some(improv_core_model::FORMULA_DISABLED.into());
        define(&mut m, 207, "Both = Base");
        reshape(&mut m, MeasureId(207)).unwrap();
        reshape(&mut m, MeasureId(210)).unwrap();

        // An input's new categories.
        m.measures.get_mut(&QTY).unwrap().categories = vec![PRODUCT];
        reshape(&mut m, QTY).unwrap();
        assert_eq!(shape(&m, 210), (ValueType::Boolean, vec![PRODUCT]));
        assert_eq!(shape(&m, 209), (number, vec![PRODUCT]));

        // A cycle is an error, not a loop.
        define(&mut m, 209, "Same = Quantity > 1");
        let f = improv_core_model::parse_formula(&m, "Quantity = Same").unwrap();
        m.measures.get_mut(&QTY).unwrap().kind = MeasureKind::Derived(f.formula);
        assert!(reshape(&mut m, QTY).unwrap_err().contains("Quantity"));
    }
}
