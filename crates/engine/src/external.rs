//! Host-side evaluation of external-function measures (Phase 6).
//!
//! An external-function measure (`Model.external_calls[m] = ExternalCall {
//! func, arg_measures }`) is computed *outside* the differential-dataflow graph:
//! at each coordinate where all argument measures have a value, we gather the
//! values and invoke the registered external function via `improv_extfn`,
//! writing the result as an ordinary input cell.
//!
//! Doing this host-side (rather than inside a DD operator) keeps the engine's
//! dataflow pure and `Send`/deterministic — external calls, which shell out to
//! a runtime, never enter the hot recompute path. It mirrors how SQL live-query
//! measures refresh: the function's output becomes input cells, and the engine
//! then recomputes ordinary dependents normally. External calls are gated on an
//! explicit refresh (they are nondeterministic sources by nature).

use crate::dataflow::{evaluate, EngineError};
use crate::session::input_cell;
use crate::CellValue;
use improv_core_model::{
    CategoryId, Coordinate, MeasureId, Model, Value, ValueError, ValueErrorKind,
};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

/// Default wall-clock deadline for a single external evaluation.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, thiserror::Error)]
pub enum ExternalError {
    #[error("{0:?} is not an external-function measure")]
    NotExternal(MeasureId),
    #[error("external function {0:?} is not registered on the model")]
    UnknownFunction(String),
    #[error("external function {func:?} failed at {coord}: {msg}")]
    Eval {
        func: String,
        coord: String,
        msg: String,
    },
    #[error("external function {func:?} takes {expected} args but the measure supplies {got}")]
    ArgCountMismatch {
        func: String,
        expected: usize,
        got: usize,
    },
    #[error("evaluating the arguments of external function {func:?}: {source}")]
    Arguments { func: String, source: EngineError },
    #[error("external function {func:?}: {msg}")]
    Dimensions { func: String, msg: String },
}

/// Recompute an external-function measure's cells by invoking its function over
/// its argument measures, coordinate by coordinate. Returns the number of cells
/// written. If the function fails at any coordinate (an exception, a timeout,
/// no usable sandbox), this returns [`ExternalError::Eval`] and leaves the
/// measure's previous cells untouched: the results are input cells, and an
/// error value cannot be stored as one.
///
/// The arguments broadcast as a formula's do: they join on the categories they
/// share, and the measure gets a cell wherever *every* one has a value. A
/// derived argument is evaluated for the call. Refused are arguments with no
/// category in common, and arguments that range over other categories than the
/// measure does (one was redefined since).
pub fn refresh_external_measure(
    model: &mut Model,
    timeout: Duration,
    measure: MeasureId,
) -> Result<usize, ExternalError> {
    let call = model
        .external_calls
        .get(&measure)
        .cloned()
        .ok_or(ExternalError::NotExternal(measure))?;

    let func = model
        .external_fns
        .get(&call.func)
        .cloned()
        .ok_or_else(|| ExternalError::UnknownFunction(call.func.clone()))?;

    if func.arity() != call.arg_measures.len() {
        return Err(ExternalError::ArgCountMismatch {
            func: call.func.clone(),
            expected: func.arity(),
            got: call.arg_measures.len(),
        });
    }

    // Evaluate everything first: a failure leaves the old cells in place.
    let (over, rows) = argument_rows(model, &call.func, &call.arg_measures)?;
    let own = model.measures.get(&measure).map(|m| &m.categories);
    if own.is_some_and(|own| own.iter().copied().collect::<BTreeSet<_>>() != over) {
        return Err(ExternalError::Dimensions {
            func: call.func.clone(),
            msg: "its arguments no longer range over the measure's categories; define the \
                  measure again"
                .into(),
        });
    }
    let mut results = Vec::with_capacity(rows.len());
    for (coord, args) in rows {
        let fail = |msg: String| ExternalError::Eval {
            func: call.func.clone(),
            coord: coord_label(model, &coord),
            msg,
        };
        for (arg, v) in call.arg_measures.iter().zip(&args) {
            if let Value::Error(e) = v {
                let name = measure_name(model, *arg);
                return Err(fail(format!("its argument {name} is {}", e.kind.code())));
            }
        }
        let v = improv_extfn::eval(&func, &args, timeout).map_err(|e| fail(e.to_string()))?;
        results.push((coord, v));
    }
    model.inputs.retain(|(m, _), _| *m != measure);
    let count = results.len();
    for (coord, v) in results {
        model.set_input(measure, coord, v);
    }
    Ok(count)
}

/// The arguments' values at each coordinate where all have one, in argument
/// order, and the categories those coordinates name.
#[allow(clippy::type_complexity)]
fn argument_rows(
    model: &Model,
    func: &str,
    args: &[MeasureId],
) -> Result<(BTreeSet<CategoryId>, BTreeMap<Coordinate, Vec<Value>>), ExternalError> {
    let derived = |m: &&MeasureId| model.measures.get(m).is_some_and(|m| m.is_derived());
    let derived: Vec<MeasureId> = args.iter().filter(derived).copied().collect();
    let computed = evaluate(model, &derived).map_err(|source| ExternalError::Arguments {
        func: func.into(),
        source,
    })?;
    // Widest first, so two arguments that only a third links do join.
    let cats = |i: usize| -> BTreeSet<CategoryId> {
        let m = model.measures.get(&args[i]);
        m.map_or_else(BTreeSet::new, |m| m.categories.iter().copied().collect())
    };
    let mut order: Vec<usize> = (0..args.len()).collect();
    order.sort_by_key(|i| std::cmp::Reverse(cats(*i).len()));

    let mut over = BTreeSet::new();
    let mut rows = BTreeMap::from([(Coordinate::new(), vec![Value::Boolean(false); args.len()])]);
    for i in order {
        let mine = cats(i);
        let shared: Vec<CategoryId> = over.intersection(&mine).copied().collect();
        if shared.is_empty() && !over.is_empty() && !mine.is_empty() {
            return Err(ExternalError::Dimensions {
                func: func.into(),
                msg: format!(
                    "its argument {} shares no category with the others, so no cell has both",
                    measure_name(model, args[i])
                ),
            });
        }
        let on = |c: &Coordinate| {
            Coordinate::from_pairs(shared.iter().filter_map(|k| Some((*k, c.get(*k)?))))
        };
        let mut index: HashMap<Coordinate, Vec<(Coordinate, Value)>> = HashMap::new();
        for (c, v) in cells(model, computed.get(&args[i]), args[i]) {
            index.entry(on(&c)).or_default().push((c, v));
        }
        rows = rows
            .into_iter()
            .flat_map(|(at, vals)| {
                let found = index.get(&on(&at)).map_or(&[][..], Vec::as_slice);
                let join = |(c, v): &(Coordinate, Value)| {
                    let (mut at, mut vals) = (at.clone(), vals.clone());
                    at.dims.extend(c.dims.iter());
                    vals[i] = v.clone();
                    (at, vals)
                };
                found.iter().map(join).collect::<Vec<_>>()
            })
            .collect();
        over.extend(mine);
    }
    Ok((over, rows))
}

/// Measure `m`'s cells: `computed`, or an input's stored ones.
fn cells(
    model: &Model,
    computed: Option<&HashMap<crate::CoordKey, CellValue>>,
    m: MeasureId,
) -> Vec<(Coordinate, Value)> {
    let Some(ty) = model.measures.get(&m).filter(|m| m.is_input()) else {
        let cell =
            |(k, v): (&crate::CoordKey, &CellValue)| Some((crate::decode_coord(k), value(v)?));
        return computed.into_iter().flatten().filter_map(cell).collect();
    };
    let stored = model.inputs.iter().filter(|((id, _), _)| *id == m);
    stored
        .filter(|(_, v)| input_cell(ty.value_type, v).is_some())
        .map(|((_, c), v)| (c.clone(), v.clone()))
        .collect()
}

/// A computed cell as a model value.
fn value(v: &CellValue) -> Option<Value> {
    Some(match v {
        CellValue::Num(bits) => Value::Number(f64::from_bits(*bits)),
        CellValue::Bool(b) => Value::Boolean(*b),
        CellValue::Text(t) => Value::Text(t.clone()),
        CellValue::Date(ms) => Value::DateTime(chrono::DateTime::from_timestamp_millis(*ms)?),
        CellValue::Err(c) => Value::Error(ValueError::new(ValueErrorKind::from_error_type(*c)?)),
    })
}

fn measure_name(model: &Model, m: MeasureId) -> String {
    let named = model.measures.get(&m).map(|m| m.name.0.clone());
    named.unwrap_or_else(|| m.0.to_string())
}

/// `Product=WidgetA, Time=Q1` (item names, falling back to ids).
fn coord_label(model: &Model, coord: &Coordinate) -> String {
    if coord.dims.is_empty() {
        return "the scalar cell".into();
    }
    coord
        .dims
        .iter()
        .map(|(c, i)| {
            let cat = model
                .categories
                .get(c)
                .map_or(c.0.to_string(), |c| c.name.0.clone());
            let item = model
                .items
                .get(i)
                .map_or(i.0.to_string(), |i| i.name.0.clone());
            format!("{cat}={item}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use improv_core_model::{
        CategoryId, ExternalCall, ExternalFn, ItemId, Language, Measure, MeasureKind, Name,
        ValueType,
    };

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

    fn base_model() -> Model {
        let mut m = Model::new();
        let product = CategoryId(2);
        m.add_category(product, "Product");
        m.add_item(ItemId(20), product, "A");
        m.add_item(ItemId(21), product, "B");
        // Two input measures over Product.
        for (id, name) in [(MeasureId(100), "X"), (MeasureId(101), "Y")] {
            m.add_measure(Measure {
                id,
                name: Name(name.into()),
                value_type: ValueType::Number,
                categories: vec![product],
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
        }
        let c = |i| Coordinate::from_pairs([(product, ItemId(i))]);
        m.set_input(MeasureId(100), c(20), Value::Number(3.0));
        m.set_input(MeasureId(100), c(21), Value::Number(10.0));
        m.set_input(MeasureId(101), c(20), Value::Number(4.0));
        m.set_input(MeasureId(101), c(21), Value::Number(20.0));
        m
    }

    #[test]
    fn unknown_function_errors() {
        let mut m = base_model();
        m.external_calls.insert(
            MeasureId(200),
            ExternalCall {
                func: "nope".into(),
                arg_measures: vec![MeasureId(100)],
                refresh_policy: Default::default(),
            },
        );

        assert!(matches!(
            refresh_external_measure(&mut m, DEFAULT_TIMEOUT, MeasureId(200)),
            Err(ExternalError::UnknownFunction(_))
        ));
    }

    #[test]
    fn arity_mismatch_errors() {
        let mut m = base_model();
        m.external_fns.insert(
            "hypot".into(),
            ExternalFn {
                name: "hypot".into(),
                language: Language::Python,
                body: "result = (args[0]**2 + args[1]**2) ** 0.5".into(),
                arg_types: vec![ValueType::Number, ValueType::Number],
                return_type: ValueType::Number,
                pure: true,
            },
        );
        // Supplies one arg but the function takes two.
        m.external_calls.insert(
            MeasureId(200),
            ExternalCall {
                func: "hypot".into(),
                arg_measures: vec![MeasureId(100)],
                refresh_policy: Default::default(),
            },
        );

        assert!(matches!(
            refresh_external_measure(&mut m, DEFAULT_TIMEOUT, MeasureId(200)),
            Err(ExternalError::ArgCountMismatch { .. })
        ));
    }

    #[test]
    fn evaluates_hypot_over_coordinates() {
        if !python_available() {
            println!("skipped: python3 not found");
            return;
        }
        let mut m = base_model();
        let hypot = ExternalFn {
            name: "hypot".into(),
            language: Language::Python,
            body: "result = (args[0]**2 + args[1]**2) ** 0.5".into(),
            arg_types: vec![ValueType::Number, ValueType::Number],
            return_type: ValueType::Number,
            pure: true,
        };
        m.external_fns.insert("hypot".into(), hypot);
        m.add_measure(Measure {
            id: MeasureId(200),
            name: Name("H".into()),
            value_type: ValueType::Number,
            categories: vec![CategoryId(2)],
            kind: MeasureKind::Input, // populated by refresh
            description: None,
            format: None,
        });
        m.external_calls.insert(
            MeasureId(200),
            ExternalCall {
                func: "hypot".into(),
                arg_measures: vec![MeasureId(100), MeasureId(101)],
                refresh_policy: Default::default(),
            },
        );

        let n = refresh_external_measure(&mut m, DEFAULT_TIMEOUT, MeasureId(200)).unwrap();
        assert_eq!(n, 2);
        // H[A] = hypot(3,4) = 5 ; H[B] = hypot(10,20) = ~22.36
        let a = Coordinate::from_pairs([(CategoryId(2), ItemId(20))]);
        assert_eq!(m.input(MeasureId(200), &a), Some(&Value::Number(5.0)));
        let b = Coordinate::from_pairs([(CategoryId(2), ItemId(21))]);
        match m.input(MeasureId(200), &b) {
            Some(Value::Number(v)) => assert!((v - 500.0_f64.sqrt()).abs() < 1e-9),
            other => panic!("expected number, got {other:?}"),
        }
    }

    /// Arguments broadcast as in a formula, and a derived one is computed,
    /// also where the file still stores cells it had as an input.
    #[test]
    fn arguments_join_on_shared_categories_and_may_be_derived() {
        let (product, time) = (CategoryId(2), CategoryId(1));
        let mut m = base_model();
        m.add_category(time, "Time");
        m.add_item(ItemId(10), time, "2025");
        m.add_item(ItemId(11), time, "2026");
        let at = |t, p| Coordinate::from_pairs([(time, ItemId(t)), (product, ItemId(p))]);
        let measure = |id, name: &str, categories| Measure {
            id: MeasureId(id),
            name: Name(name.into()),
            value_type: ValueType::Number,
            categories,
            kind: MeasureKind::Input,
            description: None,
            format: None,
        };
        m.add_measure(measure(102, "Qty", vec![time, product]));
        m.add_measure(measure(103, "Fee", vec![]));
        m.add_measure(measure(104, "Rate", vec![time]));
        m.set_input(MeasureId(102), at(10, 20), Value::Number(1.0));
        m.set_input(MeasureId(102), at(11, 20), Value::Number(2.0));
        m.set_input(MeasureId(102), at(11, 21), Value::Number(3.0));
        m.set_input(MeasureId(103), Coordinate::new(), Value::Number(0.5));
        m.set_input(
            MeasureId(104),
            Coordinate::from_pairs([(time, ItemId(11))]),
            Value::Number(7.0),
        );
        // a - b, to tell the arguments apart.
        let body = r#"wat:(module (func (export "improv_call") (param f64 f64) (result f64)
            (f64.sub (local.get 0) (local.get 1))))"#;
        let sub = ExternalFn {
            name: "sub".into(),
            language: Language::Wasm,
            body: body.into(),
            arg_types: vec![ValueType::Number; 2],
            return_type: ValueType::Number,
            pure: true,
        };
        m.external_fns.insert("sub".into(), sub);
        let call = |m: &mut Model, a: u32, b: u32, categories: Vec<CategoryId>| {
            m.add_measure(measure(200, "H", categories));
            let c = ExternalCall {
                func: "sub".into(),
                arg_measures: vec![MeasureId(a), MeasureId(b)],
                refresh_policy: Default::default(),
            };
            m.external_calls.insert(MeasureId(200), c);
            refresh_external_measure(m, DEFAULT_TIMEOUT, MeasureId(200))
                .map_err(|e| e.to_string())?;
            let cells = m.inputs.iter().filter(|((id, _), _)| id.0 == 200);
            let cells = cells.map(|((_, c), v)| (c.clone(), v.clone()));
            Ok::<_, String>(cells.collect::<BTreeMap<_, _>>())
        };
        let n = Value::Number;
        // X over Product (3, 10), Qty over Time x Product, either way round.
        let both = vec![time, product];
        assert_eq!(
            call(&mut m, 100, 102, both.clone()).unwrap(),
            BTreeMap::from([
                (at(10, 20), n(2.0)),
                (at(11, 20), n(1.0)),
                (at(11, 21), n(7.0))
            ])
        );
        assert_eq!(
            call(&mut m, 102, 104, both.clone()).unwrap(),
            BTreeMap::from([(at(11, 20), n(-5.0)), (at(11, 21), n(-4.0))])
        );
        // A scalar goes with every cell. X becomes a formula over Y (4, 20),
        // with its old cells still stored.
        let f = improv_core_model::parse_expr(&m, "IF(Y > 5, Y / (Y - 20 + Fee * 2))").unwrap();
        m.measures.get_mut(&MeasureId(100)).unwrap().kind = MeasureKind::Derived(f);
        let b = Coordinate::from_pairs([(product, ItemId(21))]);
        assert_eq!(
            call(&mut m, 100, 103, vec![product]).unwrap(),
            BTreeMap::from([(b.clone(), n(19.5))])
        );
        // An error is no argument: the refresh fails, and says where.
        m.set_input(MeasureId(103), Coordinate::new(), n(0.0));
        let e = call(&mut m, 100, 103, vec![product]).unwrap_err();
        assert!(e.contains("at Product=B: its argument X is #DIV/0!"), "{e}");
        assert_eq!(m.input(MeasureId(200), &b), Some(&n(19.5)), "kept");
        let e = call(&mut m, 101, 104, both).unwrap_err();
        assert!(e.contains("argument Rate shares no category"), "{e}");
        let e = call(&mut m, 101, 102, vec![product]).unwrap_err();
        assert!(e.contains("define the measure again"), "{e}");
    }

    #[test]
    fn coord_label_names_items_and_falls_back_to_ids() {
        let m = base_model();
        let product = CategoryId(2);
        let c = Coordinate::from_pairs([(product, ItemId(20))]);
        assert_eq!(coord_label(&m, &c), "Product=A");
        let unknown = Coordinate::from_pairs([(CategoryId(9), ItemId(99)), (product, ItemId(21))]);
        assert_eq!(coord_label(&m, &unknown), "Product=B, 9=99");
        assert_eq!(coord_label(&m, &Coordinate::new()), "the scalar cell");
    }

    #[test]
    fn zero_arg_function_fills_one_scalar_cell_and_a_failure_keeps_old_cells() {
        let mut m = base_model();
        let wasm = |name: &str, body: &str| ExternalFn {
            name: name.into(),
            language: Language::Wasm,
            body: body.into(),
            arg_types: vec![],
            return_type: ValueType::Number,
            pure: true,
        };
        m.external_fns.insert(
            "seven".into(),
            wasm(
                "seven",
                r#"wat:(module (func (export "improv_call") (result f64) f64.const 7))"#,
            ),
        );
        m.external_fns
            .insert("bad".into(), wasm("bad", "wat:(module)"));
        for (mid, func) in [(MeasureId(300), "seven"), (MeasureId(301), "bad")] {
            m.external_calls.insert(
                mid,
                ExternalCall {
                    func: func.into(),
                    arg_measures: vec![],
                    refresh_policy: Default::default(),
                },
            );
        }
        assert_eq!(
            refresh_external_measure(&mut m, DEFAULT_TIMEOUT, MeasureId(300)).unwrap(),
            1
        );
        let here = Coordinate::new();
        assert_eq!(m.input(MeasureId(300), &here), Some(&Value::Number(7.0)));
        // A failing call is an error naming the function and cell, and the
        // measure keeps the cells it had (here: one left from earlier).
        m.set_input(MeasureId(301), here.clone(), Value::Number(1.0));
        let err = refresh_external_measure(&mut m, DEFAULT_TIMEOUT, MeasureId(301)).unwrap_err();
        assert!(
            matches!(&err, ExternalError::Eval { func, coord, .. } if func == "bad" && coord == "the scalar cell"),
            "{err}"
        );
        assert_eq!(m.input(MeasureId(301), &here), Some(&Value::Number(1.0)));
        assert!(matches!(
            refresh_external_measure(&mut m, DEFAULT_TIMEOUT, MeasureId(100)),
            Err(ExternalError::NotExternal(_))
        ));
    }
}
