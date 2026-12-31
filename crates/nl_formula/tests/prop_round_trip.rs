//! Property test for the CNL round trip: `parse(describe(f)) == f`.
//!
//! The generator produces ONLY shapes the controlled grammar supports and
//! round-trips exactly:
//!   * measure refs with `over` / `by` dimension phrases (no `except`, which
//!     the surface never emits),
//!   * single-level SUM/AVG/MIN/MAX aggregation of one measure ref,
//!   * non-negative number literals, in exponent form too (`1e-10`),
//!   * arithmetic (+ - * /) grouped in any way.
//!
//! Fixture model: Time x Product x Region with three measures. Category / item
//! names are single words with no keyword collisions, so tokenization is exact.

use improv_core_model::{
    BinaryOp, CategoryId, DimensionSpec, Expr, Formula, Measure, MeasureId, MeasureKind, Model,
    Name, Value, ValueType,
};
use improv_nl_formula::{
    describe_formula, parse_nl_formula, NlContext, FUNC_AVERAGE, FUNC_MAX, FUNC_MIN, FUNC_SUM,
};
use proptest::prelude::*;

const TIME: CategoryId = CategoryId(1);
const PRODUCT: CategoryId = CategoryId(2);
const REGION: CategoryId = CategoryId(3);
const PRICE: MeasureId = MeasureId(100);
const QUANTITY: MeasureId = MeasureId(101);
const REVENUE: MeasureId = MeasureId(102);

fn fixture() -> Model {
    let mut m = Model::new();
    m.add_category(TIME, "Time");
    m.add_category(PRODUCT, "Product");
    m.add_category(REGION, "Region");
    for (id, name, cats) in [
        (PRICE, "Price", vec![PRODUCT]),
        (QUANTITY, "Quantity", vec![TIME, PRODUCT]),
        (REVENUE, "Revenue", vec![TIME, PRODUCT, REGION]),
    ] {
        m.add_measure(Measure {
            id,
            name: Name(name.into()),
            value_type: ValueType::Number,
            categories: cats,
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
    }
    m
}

/// A single measure ref with optional (over, by) dimension phrases.
/// `over` and `by` category sets are disjoint so the describe/parse pair is
/// unambiguous; each is a subset of the fixture categories in canonical order.
fn arb_ref() -> impl Strategy<Value = Expr> {
    let mids = prop::sample::select(vec![PRICE, QUANTITY, REVENUE]);
    // Choose a subset of {Time, Product, Region} for `over`, and a disjoint
    // subset for `by`. describe emits categories in the order they appear in
    // the Vec, and parse reads them back in the same order, so any order works.
    let cats = vec![TIME, PRODUCT, REGION];
    (
        mids,
        prop::sample::subsequence(cats.clone(), 0..=cats.len()),
    )
        .prop_flat_map(move |(mid, over)| {
            let remaining: Vec<CategoryId> = vec![TIME, PRODUCT, REGION]
                .into_iter()
                .filter(|c| !over.contains(c))
                .collect();
            let rlen = remaining.len();
            (
                Just(mid),
                Just(over),
                prop::sample::subsequence(remaining, 0..=rlen),
            )
                .prop_map(|(mid, over, by)| {
                    Expr::Ref(
                        mid,
                        DimensionSpec {
                            over,
                            by,
                            except: vec![],
                        },
                    )
                })
        })
}

/// An aggregation call over a single measure ref.
fn arb_agg() -> impl Strategy<Value = Expr> {
    let funcs = prop::sample::select(vec![FUNC_SUM, FUNC_AVERAGE, FUNC_MIN, FUNC_MAX]);
    (funcs, arb_ref()).prop_map(|(f, r)| Expr::Call(f, vec![r]))
}

/// A finite non-negative number literal: whole numbers, and any bit
/// pattern down to the subnormals (`2.5`, `1e-10`, `6.02e23`).
fn arb_number() -> impl Strategy<Value = Expr> {
    use prop::num::f64::{NORMAL, POSITIVE, SUBNORMAL, ZERO};
    let n = prop_oneof![
        (0u32..10_000).prop_map(f64::from),
        POSITIVE | NORMAL | SUBNORMAL | ZERO,
    ];
    n.prop_map(|n| Expr::Literal(Value::Number(n)))
}

/// Any tree of the four operators over refs, aggregations and numbers, in
/// any shape: where the parser would group the words otherwise, describe has
/// to write parentheses.
fn arb_expr() -> impl Strategy<Value = Expr> {
    let leaf = prop_oneof![arb_ref(), arb_agg(), arb_number()];
    leaf.prop_recursive(5, 32, 2, |inner| {
        let ops = vec![BinaryOp::Add, BinaryOp::Sub, BinaryOp::Mul, BinaryOp::Div];
        (prop::sample::select(ops), inner.clone(), inner)
            .prop_map(|(op, l, r)| Expr::BinaryOp(op, Box::new(l), Box::new(r)))
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// parse(describe(f)) reproduces f exactly for supported shapes.
    #[test]
    fn cnl_round_trip(expr in arb_expr()) {
        let m = fixture();
        let ctx = NlContext::new(&m);
        let f = Formula::new(expr.clone());
        let text = describe_formula(&ctx, &f);
        let reparsed = parse_nl_formula(&ctx, &text)
            .unwrap_or_else(|e| panic!("reparse of {text:?} failed: {e}"));
        prop_assert_eq!(reparsed.expr, expr, "round trip via {:?}", text);
    }
}
