//! Edge-case coverage for the CNL parser and describer: every operator
//! spelling, dimension phrase and error path, plus describe's fallbacks for
//! shapes outside the CNL surface.

use improv_core_model::{
    BinaryOp, CategoryId, DimensionSpec, Expr, Formula, FuncId, Measure, MeasureId, MeasureKind,
    Model, Name, UnaryOp, Value, ValueType,
};
use improv_nl_formula::{
    describe_formula, parse_nl_formula, NlContext, NlError, FUNC_AVERAGE, FUNC_MAX, FUNC_MIN,
    FUNC_SUM,
};

const TIME: CategoryId = CategoryId(1);
const PRODUCT: CategoryId = CategoryId(2);
const PRICE: MeasureId = MeasureId(100);
const QTY: MeasureId = MeasureId(101);

fn model() -> Model {
    let mut m = Model::new();
    m.add_category(TIME, "Time");
    m.add_category(PRODUCT, "Product");
    for (id, name) in [(PRICE, "Price"), (QTY, "Quantity")] {
        m.add_measure(Measure {
            id,
            name: Name(name.into()),
            value_type: ValueType::Number,
            categories: vec![TIME, PRODUCT],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
    }
    m
}

fn parse(text: &str) -> Result<Expr, NlError> {
    let m = model();
    parse_nl_formula(&NlContext::new(&m), text).map(|f| f.expr)
}

fn r(id: MeasureId) -> Expr {
    Expr::Ref(id, DimensionSpec::default())
}

fn bin(op: BinaryOp, l: Expr, rhs: Expr) -> Expr {
    Expr::BinaryOp(op, Box::new(l), Box::new(rhs))
}

#[test]
fn every_operator_spelling_parses() {
    for (text, op) in [
        ("price plus quantity", BinaryOp::Add),
        ("price + quantity", BinaryOp::Add),
        ("price minus quantity", BinaryOp::Sub),
        ("price-quantity", BinaryOp::Sub),
        ("price times quantity", BinaryOp::Mul),
        ("price*quantity", BinaryOp::Mul),
        ("price divided by quantity", BinaryOp::Div),
        ("price / quantity", BinaryOp::Div),
    ] {
        assert_eq!(parse(text).unwrap(), bin(op, r(PRICE), r(QTY)), "{text}");
    }
}

#[test]
fn copula_parens_numbers_and_punctuation() {
    // "<subject> is ..." strips the subject; the last `.` ends the sentence.
    assert_eq!(
        parse("Revenue is (Price plus 2) times Quantity.").unwrap(),
        bin(
            BinaryOp::Mul,
            bin(BinaryOp::Add, r(PRICE), Expr::Literal(Value::Number(2.0))),
            r(QTY)
        )
    );
    assert_eq!(
        parse("x equals 3").unwrap(),
        Expr::Literal(Value::Number(3.0))
    );
    // A number keeps its point and exponent; a sentence's `.` still ends it.
    let lit = |n| Expr::Literal(Value::Number(n));
    assert_eq!(
        parse("price plus 2.5.").unwrap(),
        bin(BinaryOp::Add, r(PRICE), lit(2.5))
    );
    assert_eq!(
        parse("price minus 1e-10").unwrap(),
        bin(BinaryOp::Sub, r(PRICE), lit(1e-10))
    );
    assert_eq!(parse("6.02E+23").unwrap(), lit(6.02e23));
    assert_eq!(
        parse("2-1").unwrap(),
        bin(BinaryOp::Sub, lit(2.0), lit(1.0))
    );
    assert_eq!(parse("1e999"), Err(NlError::Unexpected("1e999".into())));
    // A word not starting with a digit is a name, even `inf`.
    assert_eq!(parse("inf"), Err(NlError::UnknownMeasure("inf".into())));
    assert_eq!(parse("1.2.3"), Err(NlError::Unexpected(".3".into())));
    // "divided" without "by" is not an operator: trailing junk.
    assert_eq!(
        parse("price divided quantity"),
        Err(NlError::Unexpected("divided".into()))
    );
}

/// A front end tries this grammar on what the formula language refused, so a
/// `.` or `,` that may belong to a number is an error here too: dropping it
/// read `Price * .5` as ten times as much.
#[test]
fn punctuation_in_or_before_a_number_is_refused() {
    for (text, at) in [
        ("price * .5", ".5"),
        ("price - .25", ".25"),
        ("price * (1 - .1)", ".1)"),
        ("price times .5.", ".5."),
        (".5 * price", ".5"),
        ("price * 1,5", ",5"),
        ("price * 1,500", ",500"),
        ("price * 1, 5", ","),
        ("price * ,5", ",5"),
        ("price * 1. 5", "."),
        ("price * 1.e3", ".e3"),
        ("price * 1 .5", ".5"),
        ("price * 1 . 5", "."),
        ("price * 5..", ".."),
        ("price . quantity", "."),
    ] {
        assert_eq!(parse(text), Err(NlError::Unexpected(at.into())), "{text}");
    }
    let half = bin(BinaryOp::Mul, r(PRICE), Expr::Literal(Value::Number(0.5)));
    for text in ["price * 0.5", "price times 0.5.", "price times 0.5 . "] {
        assert_eq!(parse(text).as_ref(), Ok(&half), "{text}");
    }
    // A comma between words is a sentence's.
    assert_eq!(
        parse("Revenue is price, times quantity."),
        Ok(bin(BinaryOp::Mul, r(PRICE), r(QTY)))
    );
}

/// `(Price - Quantity) * 2` was described as `Price minus Quantity times 2`,
/// another formula.
#[test]
fn describe_keeps_the_parentheses_a_formula_needs() {
    let m = model();
    let ctx = NlContext::new(&m);
    let two = || Expr::Literal(Value::Number(2.0));
    let sub = || bin(BinaryOp::Sub, r(PRICE), r(QTY));
    for (e, want) in [
        (
            bin(BinaryOp::Mul, sub(), two()),
            "(Price minus Quantity) times 2",
        ),
        (
            bin(BinaryOp::Sub, two(), sub()),
            "2 minus (Price minus Quantity)",
        ),
        (
            bin(BinaryOp::Sub, sub(), two()),
            "Price minus Quantity minus 2",
        ),
        (
            Expr::UnaryOp(UnaryOp::Neg, Box::new(sub())),
            "negative (Price minus Quantity)",
        ),
        (
            Expr::UnaryOp(UnaryOp::Not, Box::new(bin(BinaryOp::Gt, sub(), two()))),
            "not (Price minus Quantity is greater than 2)",
        ),
        (
            bin(BinaryOp::Pow, bin(BinaryOp::Pow, r(PRICE), two()), two()),
            "(Price to the power of 2) to the power of 2",
        ),
    ] {
        assert_eq!(describe_formula(&ctx, &Formula::new(e)), want);
    }
}

#[test]
fn aggregations_and_dimension_phrases() {
    let spec = |over: Vec<CategoryId>, by: Vec<CategoryId>| DimensionSpec {
        by,
        over,
        except: vec![],
    };
    for (word, f) in [
        ("sum", FUNC_SUM),
        ("average", FUNC_AVERAGE),
        ("min", FUNC_MIN),
        ("max", FUNC_MAX),
    ] {
        let want = Expr::Call(f, vec![Expr::Ref(PRICE, spec(vec![TIME], vec![]))]);
        assert_eq!(
            parse(&format!("the {word} of price over time")).unwrap(),
            want
        );
        assert_eq!(parse(&format!("{word} of price over time")).unwrap(), want);
    }
    assert_eq!(
        parse("price by time and product").unwrap(),
        Expr::Ref(PRICE, spec(vec![], vec![TIME, PRODUCT]))
    );
    assert_eq!(
        parse("price over product for each time").unwrap(),
        Expr::Ref(PRICE, spec(vec![PRODUCT], vec![TIME]))
    );
    // "for" not followed by "each" ends the ref (then is trailing junk).
    assert_eq!(
        parse("price for time"),
        Err(NlError::Unexpected("for".into()))
    );
}

#[test]
fn parse_errors_are_specific() {
    for (text, want) in [
        ("", NlError::Empty),
        ("   ", NlError::Empty),
        ("price plus", NlError::UnexpectedEof),
        ("(price plus quantity", NlError::Unexpected("<eof>".into())),
        ("(price quantity)", NlError::Unexpected("quantity".into())),
        ("sum price", NlError::Unexpected("price".into())),
        ("sum of", NlError::UnexpectedEof),
        ("sum of over", NlError::Unexpected("over".into())),
        ("cost plus price", NlError::UnknownMeasure("cost".into())),
        ("price over", NlError::UnexpectedEof),
        (
            "price over region",
            NlError::UnknownCategory("region".into()),
        ),
        ("price over the", NlError::Unexpected("the".into())),
        ("price over time and", NlError::UnexpectedEof),
        ("the price", NlError::Unexpected("the".into())),
    ] {
        assert_eq!(parse(text), Err(want), "{text:?}");
    }
    assert_eq!(NlError::Empty.to_string(), "empty input");
}

#[test]
fn describe_renders_every_shape() {
    let m = model();
    let ctx = NlContext::new(&m);
    let d = |e: Expr| describe_formula(&ctx, &Formula::new(e));
    let words = [
        (BinaryOp::Add, "plus"),
        (BinaryOp::Sub, "minus"),
        (BinaryOp::Mul, "times"),
        (BinaryOp::Div, "divided by"),
        (BinaryOp::And, "and"),
        (BinaryOp::Or, "or"),
        (BinaryOp::Eq, "equals"),
        (BinaryOp::Ne, "does not equal"),
        (BinaryOp::Lt, "is less than"),
        (BinaryOp::Le, "is at most"),
        (BinaryOp::Gt, "is greater than"),
        (BinaryOp::Ge, "is at least"),
    ];
    for (op, word) in words {
        assert_eq!(
            d(bin(op, r(PRICE), r(QTY))),
            format!("Price {word} Quantity")
        );
    }
    assert_eq!(
        d(Expr::UnaryOp(UnaryOp::Neg, Box::new(r(PRICE)))),
        "negative Price"
    );
    assert_eq!(d(Expr::Literal(Value::Boolean(true))), "Boolean(true)");
    assert_eq!(d(Expr::Literal(Value::Number(2.5))), "2.5");
    assert_eq!(d(Expr::Literal(Value::Number(-3.0))), "-3");
    assert_eq!(d(Expr::Literal(Value::Number(-1e-10))), "-1e-10");
    assert_eq!(d(Expr::Literal(Value::Number(6.02e23))), "6.02e23");
    for (f, word) in [
        (FUNC_SUM, "sum"),
        (FUNC_AVERAGE, "average"),
        (FUNC_MIN, "min"),
        (FUNC_MAX, "max"),
    ] {
        assert_eq!(
            d(Expr::Call(f, vec![r(PRICE)])),
            format!("the {word} of Price")
        );
    }
    assert_eq!(d(Expr::Literal(Value::Number(f64::INFINITY))), "inf");
    assert_eq!(
        d(Expr::Call(FuncId(999), vec![r(PRICE), r(QTY)])),
        "function 999(Price, Quantity)"
    );
    // A registry function renders by name.
    assert_eq!(
        d(Expr::Call(
            FuncId(11),
            vec![r(PRICE), Expr::Literal(Value::Number(2.0))]
        )),
        "ROUND(Price, 2)"
    );
    // Unknown ids fall back to numeric names.
    let ghost = DimensionSpec {
        by: vec![CategoryId(9)],
        over: vec![CategoryId(8)],
        except: vec![],
    };
    assert_eq!(
        d(Expr::Ref(MeasureId(7), ghost)),
        "measure 7 over category 8 for each category 9"
    );
}
