use super::calc::{self, Cache};
use super::*;

fn col(name: &str, ty: &str) -> Column {
    Column {
        name: name.into(),
        ty: ty.into(),
    }
}

fn line_of(e: Error) -> usize {
    match e {
        Error::Line { line, .. } => line,
        other => panic!("expected a line error, got {other}"),
    }
}

/// One result row of `improv(source, model)`, as the extension writes it.
#[derive(Debug, Clone, PartialEq)]
struct Row {
    measure: String,
    /// Per category; `None` where the measure does not range over it.
    dims: Vec<Option<String>>,
    value: Option<f64>,
    text: String,
}

/// [`cells`], collected as one [`Row`] per derived cell.
fn run(
    spec: &Spec,
    bound: &Bound,
    items: &[Vec<String>],
    facts: Vec<Vec<FactRow>>,
) -> Result<Vec<Row>> {
    let c = cells(spec, bound, items, facts)?;
    Ok(c.range(0..c.len())
        .map(|r| Row {
            measure: r.measure.to_string(),
            dims: (0..spec.categories.len())
                .map(|i| r.dim(i).map(str::to_string))
                .collect(),
            value: calc::number(r.value),
            text: r.value.to_string(),
        })
        .collect())
}

const REVENUE: &str = "
# Time x Product revenue
category Time = year
category Product = product
input Price = price
input Quantity = qty sum
Revenue = Price * Quantity
Share = Revenue / SUM(Revenue OVER Product)
Growth = Revenue - PREV(Revenue, Time, 1, 0)
";

fn columns() -> Vec<Column> {
    vec![
        col("year", "INTEGER"),
        col("product", "VARCHAR"),
        col("price", "DECIMAL(10,2)"),
        col("qty", "BIGINT"),
    ]
}

#[test]
fn spec_lines() {
    let s = parse_spec(REVENUE).unwrap();
    assert_eq!(
        s.categories,
        [
            CategorySpec {
                name: "Time".into(),
                column: "year".into(),
                line: 3
            },
            CategorySpec {
                name: "Product".into(),
                column: "product".into(),
                line: 4
            },
        ]
    );
    assert_eq!(s.inputs[0].agg, None);
    assert_eq!(s.inputs[1].agg.as_deref(), Some("sum"));
    assert_eq!(
        s.derived[2].text,
        "Growth = Revenue - PREV(Revenue, Time, 1, 0)"
    );
    assert_eq!(s.derived[2].line, 9);
    // Keywords are case-insensitive; aggregations too; `--` comments.
    let s = parse_spec("-- c\nCATEGORY T = t\nInput X = x AVG\nY = X").unwrap();
    assert_eq!(s.inputs[0].agg.as_deref(), Some("avg"));
    // A measure may be named after a keyword: `input = ...` is a derived line.
    let s = parse_spec("category T = t\ninput = 1 + 1").unwrap();
    assert_eq!(s.derived[0].text, "input = 1 + 1");
}

#[test]
fn quoted_columns() {
    let s = parse_spec("category T = \"fiscal \"\"year\"\"\"\ninput V = \"the value\" max\nW = V")
        .unwrap();
    assert_eq!(s.categories[0].column, "fiscal \"year\"");
    assert_eq!(s.inputs[0].column, "the value");
    assert_eq!(s.inputs[0].agg.as_deref(), Some("max"));
    for bad in ["category T = \"open", "category T = \"\""] {
        let e = parse_spec(&format!("{bad}\nW = 1")).unwrap_err();
        assert!(e.to_string().contains("quoted column"), "{e}");
    }
}

#[test]
fn spec_errors_name_the_line() {
    let cases = [
        (
            "category T = t\nnonsense here\nW = 1",
            2,
            "expected `category",
        ),
        (
            "category T = t\ncategory 9x = u\nW = 1",
            2,
            "invalid category name",
        ),
        (
            "category T = t\ncategory Measure = v\nW = 1",
            2,
            "result column",
        ),
        (
            "category T = t\ncategory value_text = v\nW = 1",
            2,
            "result column",
        ),
        (
            "category T = t\ncategory t = u\nW = 1",
            2,
            "already declared on line 1",
        ),
        ("category T = t extra\nW = 1", 1, "unexpected \"extra\""),
        (
            "category T = t\ninput X = x median\nW = 1",
            2,
            "agg must be",
        ),
        (
            "category T = t\ninput X = x sum more\nW = 1",
            2,
            "unexpected",
        ),
        ("category T =\nW = 1", 1, "expected a column name"),
        ("category T = t\nW = 1\nW = 2", 3, "already declared"),
    ];
    for (text, line, want) in cases {
        let e = parse_spec(text).unwrap_err();
        assert!(e.to_string().contains(want), "{text:?}: {e}");
        assert!(
            e.to_string()
                .starts_with(&format!("improv: model line {line}:")),
            "{e}"
        );
    }
    let e = parse_spec("W = 1").unwrap_err();
    assert!(e.to_string().contains("no category"), "{e}");
    let e = parse_spec("category T = t\ninput X = x").unwrap_err();
    assert!(e.to_string().contains("no derived measure"), "{e}");
}

#[test]
fn binding() {
    let s = parse_spec(REVENUE).unwrap();
    let b = bind(&s, &columns()).unwrap();
    assert_eq!(b.dims, ["year", "product"]);
    assert_eq!(
        b.inputs,
        [
            ("price".to_string(), ValueType::Number),
            ("qty".to_string(), ValueType::Number)
        ]
    );
    // Case-insensitive: the source's spelling wins.
    let s = parse_spec("category T = YEAR\ninput F = Flag\nW = F").unwrap();
    let b = bind(&s, &[col("year", "INTEGER"), col("flag", "BOOLEAN")]).unwrap();
    assert_eq!(b.dims, ["year"]);
    assert_eq!(b.inputs, [("flag".to_string(), ValueType::Boolean)]);
    let s = parse_spec("category T = y\ninput N = name count\ninput S = name\nW = N").unwrap();
    let b = bind(&s, &[col("y", "DATE"), col("name", "VARCHAR")]).unwrap();
    assert_eq!(
        b.inputs,
        [
            ("name".to_string(), ValueType::Number),
            ("name".to_string(), ValueType::Text)
        ]
    );
}

#[test]
fn binding_errors() {
    let s = parse_spec(REVENUE).unwrap();
    let e = bind(&s, &columns()[1..]).unwrap_err();
    assert_eq!(line_of(e.clone()), 3);
    assert!(
        e.to_string()
            .contains("no column \"year\" (it has: product, price, qty)"),
        "{e}"
    );
    let s = parse_spec("category T = t\ninput X = x\nW = X").unwrap();
    let e = bind(&s, &[col("t", "INTEGER")]).unwrap_err();
    assert_eq!(line_of(e), 2);
    let e = bind(&s, &[col("t", "INTEGER"), col("x", "BLOB")]).unwrap_err();
    assert!(
        e.to_string().contains("model line 2: X:") && e.to_string().contains("BLOB"),
        "{e}"
    );
    for agg in ["count", "count_distinct"] {
        let s = parse_spec(&format!("category T = t\ninput X = x {agg}\nW = X")).unwrap();
        let b = bind(&s, &[col("t", "INTEGER"), col("x", "BLOB")]).unwrap();
        assert_eq!(b.inputs, [("x".to_string(), ValueType::Number)]);
    }
    let s = parse_spec("category T = t\ninput X = x sum\nW = X").unwrap();
    let e = bind(&s, &[col("t", "INTEGER"), col("x", "VARCHAR")]).unwrap_err();
    assert!(e.to_string().contains("needs a number column"), "{e}");
}

#[test]
fn sql() {
    // A name, also one that begins with a keyword.
    for name in ["sales", "from_erp", "values2024", "WITH$x", "selectés"] {
        assert_eq!(source_sql(name), format!("{name}\n"));
    }
    assert_eq!(source_sql(" main.\"Sales\" ; "), "main.\"Sales\"\n");
    for q in [
        "SELECT * FROM t",
        "with x as (select 1) select * from x",
        "FROM t",
        "VALUES (1)",
        "values(1)",
        "(SELECT 1)",
        "-- all\n /* of\nit */ FROM t -- end",
    ] {
        assert_eq!(source_sql(q), format!("({q}\n) AS improv_source"));
    }
    assert_eq!(source_sql("(SELECT 1);"), "((SELECT 1)\n) AS improv_source");
    // Nothing but a comment is left for DuckDB to report.
    assert_eq!(source_sql("-- only"), "-- only\n");
    assert_eq!(source_sql("/* open"), "/* open\n");
    assert_eq!(
        describe_sql("FROM t WHERE a = 'x'"),
        "DESCRIBE SELECT * FROM system.main.query('SELECT * FROM (FROM t WHERE a = ''x''\n) \
         AS improv_source')"
    );
    assert_eq!(describe_pivot_sql("t"), "DESCRIBE SELECT * FROM t\n");
    let pivot = "PIVOT statements without explicit IN clauses are not supported";
    assert!(needs_pivot_sql(&format!("Parser Error: {pivot}")));
    assert!(!needs_pivot_sql(&format!(
        "Parser Error: Expected a single SELECT: {pivot}"
    )));
    assert_eq!(
        items_sql("t", "year"),
        "SELECT CAST(\"year\" AS VARCHAR) FROM t\n WHERE \"year\" IS NOT NULL \
         GROUP BY 1 ORDER BY min(\"year\") ASC, 1 ASC"
    );
    let s = parse_spec(REVENUE).unwrap();
    let b = bind(&s, &columns()).unwrap();
    assert_eq!(
        input_sql("t", &s, &b, 0).unwrap(),
        "SELECT \"year\"::text, \"product\"::text, \"price\"::float8 FROM t\n"
    );
    assert_eq!(
        input_sql("t", &s, &b, 1).unwrap(),
        "SELECT \"year\"::text, \"product\"::text, sum(\"qty\")::float8 FROM t\n GROUP BY 1, 2"
    );
    // An enum input has no SQL reading; reported on its line.
    let mut b = b;
    b.inputs[0].1 = ValueType::Enum;
    assert_eq!(line_of(input_sql("t", &s, &b, 0).unwrap_err()), 5);
}

#[test]
fn temp_name_traps() {
    let names = |s| possible_names(s).collect::<Vec<_>>();
    for (source, name) in [
        ("main.sales", "sales"),
        ("SELECT max(v) FROM t1, (FROM Ünï)", "Ünï"),
        ("FROM \"two words\" -- t", "two words"),
        ("query_table('a b')", "a b"),
        ("a \"b", "a \"b"),
    ] {
        assert!(names(source).contains(&name), "{source}: {name}");
    }
    let names = ["a".to_string(), "b\"c".to_string()];
    assert_eq!(
        traps_sql(&names[1..]),
        "CREATE TEMP TABLE improv_no_table_0_(x INTEGER); \
         CREATE OR REPLACE TEMP VIEW \"b\"\"c\" AS FROM temp.main.improv_no_table_0_; \
         DROP TABLE temp.main.improv_no_table_0_;"
    );
    let error = |i: usize| format!("Catalog Error: Table with name improv_no_table_{i}_ does not");
    assert_eq!(trapped(&names, &error(1)), Some("b\"c"));
    assert_eq!(trapped(&names, &error(10)), None);
    assert_eq!(trapped(&names, "Table with name a does not exist"), None);
}

/// The canonical Time x Product oracle (values checked by hand).
fn oracle() -> Vec<Row> {
    let s = parse_spec(REVENUE).unwrap();
    let b = bind(&s, &columns()).unwrap();
    let items = vec![
        vec!["2024".to_string(), "2025".to_string()],
        vec!["WidgetA".to_string(), "WidgetB".to_string()],
    ];
    let row = |t: &str, p: &str, v: f64| {
        (
            vec![Some(t.to_string()), Some(p.to_string())],
            Some(CellValue::num(v)),
        )
    };
    let price = vec![
        row("2024", "WidgetA", 10.0),
        row("2024", "WidgetB", 20.0),
        row("2025", "WidgetA", 11.0),
        row("2025", "WidgetB", 20.0),
    ];
    let qty = vec![
        row("2024", "WidgetA", 100.0),
        row("2024", "WidgetB", 50.0),
        row("2025", "WidgetA", 120.0),
        row("2025", "WidgetB", 40.0),
    ];
    run(&s, &b, &items, vec![price, qty]).unwrap()
}

#[test]
fn time_by_product_oracle() {
    let rows = oracle();
    let got: Vec<(String, Vec<Option<String>>, String)> = rows
        .iter()
        .map(|r| (r.measure.clone(), r.dims.clone(), r.text.clone()))
        .collect();
    let d = |t: &str, p: &str| vec![Some(t.to_string()), Some(p.to_string())];
    let want = vec![
        ("Revenue", d("2024", "WidgetA"), "1000"),
        ("Revenue", d("2024", "WidgetB"), "1000"),
        ("Revenue", d("2025", "WidgetA"), "1320"),
        ("Revenue", d("2025", "WidgetB"), "800"),
        ("Share", d("2024", "WidgetA"), "0.5"),
        ("Share", d("2024", "WidgetB"), "0.5"),
        ("Share", d("2025", "WidgetA"), "0.622641509433962"),
        ("Share", d("2025", "WidgetB"), "0.377358490566038"),
        ("Growth", d("2024", "WidgetA"), "1000"),
        ("Growth", d("2024", "WidgetB"), "1000"),
        ("Growth", d("2025", "WidgetA"), "320"),
        ("Growth", d("2025", "WidgetB"), "-200"),
    ];
    let want: Vec<_> = want
        .into_iter()
        .map(|(m, d, v)| (m.to_string(), d, v.to_string()))
        .collect();
    assert_eq!(got, want);
    assert_eq!(rows[6].value, Some(1320.0 / 2120.0));
    // Deterministic run to run.
    assert_eq!(oracle(), rows);
}

#[test]
fn cells_stream_in_any_chunks() {
    let s = parse_spec(REVENUE).unwrap();
    let b = bind(&s, &columns()).unwrap();
    let items = vec![
        vec!["2024".to_string(), "2025".to_string()],
        vec!["WidgetA".to_string(), "WidgetB".to_string()],
    ];
    let row = |t: &str, p: &str, v: f64| {
        (
            vec![Some(t.to_string()), Some(p.to_string())],
            Some(CellValue::num(v)),
        )
    };
    let facts = || {
        let f = |a, b, c, d| {
            vec![
                row("2024", "WidgetA", a),
                row("2024", "WidgetB", b),
                row("2025", "WidgetA", c),
                row("2025", "WidgetB", d),
            ]
        };
        vec![f(10.0, 20.0, 11.0, 20.0), f(100.0, 50.0, 120.0, 40.0)]
    };
    let c = cells(&s, &b, &items, facts()).unwrap();
    assert_eq!((c.len(), c.is_empty()), (12, false));
    let all = run(&s, &b, &items, facts()).unwrap();
    let key = |r: CellRow<'_>| {
        (
            r.measure.to_string(),
            r.dim(0).map(str::to_string),
            r.value.to_string(),
        )
    };
    // Every chunk size, across the measures' boundaries (rows 4 and 8).
    for n in 1..=13 {
        let mut got = Vec::new();
        let mut at = 0;
        while at < c.len() {
            got.extend(c.range(at..at + n).map(key));
            at += n;
        }
        let want: Vec<_> = all
            .iter()
            .map(|r| (r.measure.clone(), r.dims[0].clone(), r.text.clone()))
            .collect();
        assert_eq!(got, want, "chunks of {n}");
    }
    assert_eq!(c.range(12..20).count(), 0);
    assert_eq!(
        c.range(3..5).map(|r| r.measure).collect::<Vec<_>>(),
        ["Revenue", "Share"]
    );
    // A model with no derived cells.
    let s = parse_spec("category T = t\ninput X = x\nW = X").unwrap();
    let b = bind(&s, &[col("t", "INTEGER"), col("x", "DOUBLE")]).unwrap();
    let c = cells(&s, &b, &[vec!["1".to_string()]], vec![vec![]]).unwrap();
    assert!(c.is_empty());
    assert_eq!(c.range(0..10).count(), 0);
}

#[test]
fn measures_over_fewer_categories_and_text_values() {
    let s = parse_spec(
        "category Time = t\ncategory Product = p\ninput Q = q\ninput Name = n\n\
         Total = SUM(Q OVER Product)\nLabel = Name & \"!\"\nBad = Q / 0",
    )
    .unwrap();
    let b = bind(
        &s,
        &[
            col("t", "INTEGER"),
            col("p", "VARCHAR"),
            col("q", "DOUBLE"),
            col("n", "VARCHAR"),
        ],
    )
    .unwrap();
    let items = vec![
        vec!["1".to_string()],
        vec!["a".to_string(), "b".to_string()],
    ];
    let dims = |p: &str| vec![Some("1".to_string()), Some(p.to_string())];
    let q = vec![
        (dims("a"), Some(CellValue::num(2.0))),
        (dims("b"), Some(CellValue::num(3.0))),
        // NULL dimension: skipped; NULL value: no cell.
        (vec![None, Some("a".into())], Some(CellValue::num(9.0))),
    ];
    let n = vec![
        (dims("a"), Some(CellValue::Text("x".into()))),
        (dims("b"), None),
    ];
    let rows = run(&s, &b, &items, vec![q, n]).unwrap();
    let total: Vec<_> = rows.iter().filter(|r| r.measure == "Total").collect();
    assert_eq!(total.len(), 1);
    assert_eq!(total[0].dims, [Some("1".to_string()), None]);
    assert_eq!(total[0].value, Some(5.0));
    let label: Vec<_> = rows.iter().filter(|r| r.measure == "Label").collect();
    assert_eq!(label.len(), 1);
    assert_eq!((label[0].value, label[0].text.as_str()), (None, "x!"));
    let bad: Vec<_> = rows.iter().filter(|r| r.measure == "Bad").collect();
    assert_eq!(bad.len(), 2);
    assert_eq!((bad[0].value, bad[0].text.as_str()), (None, "#DIV/0!"));
}

#[test]
fn run_errors() {
    let s = parse_spec("category T = t\ninput X = x\nW = X + Nope").unwrap();
    let b = bind(&s, &[col("t", "INTEGER"), col("x", "DOUBLE")]).unwrap();
    let items = vec![vec!["1".to_string()]];
    let e = run(&s, &b, &items, vec![vec![]]).unwrap_err();
    assert_eq!(line_of(e.clone()), 3);
    assert!(e.to_string().contains("unknown measure: Nope"), "{e}");
    // Two rows on one coordinate without an aggregation.
    let s = parse_spec("category T = t\ninput X = x\nW = X").unwrap();
    let one = || (vec![Some("1".to_string())], Some(CellValue::num(1.0)));
    let e = run(&s, &b, &items, vec![vec![one(), one()]]).unwrap_err();
    assert_eq!(line_of(e.clone()), 2);
    assert!(
        e.to_string().contains("coordinate (1); add an aggregation"),
        "{e}"
    );
    // A row for an item the category does not list.
    let two = (vec![Some("2".to_string())], Some(CellValue::num(1.0)));
    let e = run(&s, &b, &items, vec![vec![one(), two]]).unwrap_err();
    assert_eq!(line_of(e.clone()), 1);
    assert!(
        e.to_string().contains("T: an input has a row for \"2\""),
        "{e}"
    );
    // A row of the wrong width is the caller's bug, reported as a model error.
    let e = run(&s, &b, &items, vec![vec![(vec![], None)]]).unwrap_err();
    assert!(matches!(e, Error::Model(_)), "{e}");
    // A measure over no category is one row.
    let s = parse_spec("category T = t\ninput X = x\nW = SUM(X OVER T)").unwrap();
    let rows = run(&s, &b, &items, vec![vec![one()]]).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((&rows[0].dims[..], rows[0].value), (&[None][..], Some(1.0)));
    // An enum-typed input is refused when the model is built.
    let mut b2 = b.clone();
    b2.inputs[0].1 = ValueType::Enum;
    let s = parse_spec("category T = t\ninput X = x\nW = X").unwrap();
    assert!(run(&s, &b2, &items, vec![vec![]]).is_err());
}

#[test]
fn recurrence_along_a_category() {
    // A running total: PREV of itself, defaulting to 0 before the first item.
    let s = parse_spec("category T = t\ninput X = x\nW = PREV(W, T, 1, 0) + X").unwrap();
    let b = bind(&s, &[col("t", "INTEGER"), col("x", "DOUBLE")]).unwrap();
    let items = vec![vec!["1".to_string(), "2".to_string(), "3".to_string()]];
    let x = |t: &str, v: f64| (vec![Some(t.to_string())], Some(CellValue::num(v)));
    let rows = run(
        &s,
        &b,
        &items,
        vec![vec![x("1", 1.0), x("2", 2.0), x("3", 4.0)]],
    )
    .unwrap();
    let v: Vec<_> = rows.iter().map(|r| r.value).collect();
    assert_eq!(v, [Some(1.0), Some(3.0), Some(7.0)]);
}

#[test]
fn functions_registry() {
    let all = function_rows(None);
    assert_eq!(all.len(), functions::all().count());
    let pmt = all.iter().find(|f| f.name == "PMT").unwrap();
    assert_eq!(pmt.category, "financial");
    assert_eq!(pmt.returns, "number");
    assert!(
        pmt.signature.starts_with("PMT(rate, nper, pv"),
        "{}",
        pmt.signature
    );
    assert!(all.iter().any(|f| f.aliases.is_some()));
    for r in &all {
        assert!(
            !r.description.is_empty() && !r.category.is_empty(),
            "{}",
            r.name
        );
    }
    let hits = function_rows(Some("pmt"));
    assert_eq!(hits[0].name, "PMT");
    assert!(function_rows(Some("zzzz-no-such")).is_empty());
    // Every category and return spelling is reachable.
    let cats: std::collections::BTreeSet<_> = all.iter().map(|f| f.category).collect();
    assert_eq!(cats.len(), 11, "{cats:?}");
    let rets: std::collections::BTreeSet<_> = all.iter().map(|f| f.returns).collect();
    assert_eq!(rets.len(), 5, "{rets:?}");
}

fn text(c: &Cache, f: &str, inputs: Option<&str>) -> Option<String> {
    c.calc(f, inputs).unwrap().map(|v| v.to_string())
}

#[test]
fn calc_values() {
    let c = Cache::default();
    assert_eq!(text(&c, "1 + 2 * 3", None).as_deref(), Some("7"));
    assert_eq!(text(&c, "2.5E+3 * 1e-3", None).as_deref(), Some("2.5"));
    assert_eq!(
        text(&c, "=ROUND(2.675, 2)", Some("")).as_deref(),
        Some("2.68")
    );
    let pmt = c
        .calc(
            "ROUND(PMT(rate/12, n, -pv), 2)",
            Some(r#"{"rate": 0.06, "n": 360, "pv": 200000}"#),
        )
        .unwrap()
        .unwrap();
    assert_eq!(calc::number(&pmt), Some(1199.1));
    assert_eq!(
        text(&c, r#"UPPER(name) & "!""#, Some(r#"{"name": "ada"}"#)).as_deref(),
        Some("ADA!")
    );
    assert_eq!(
        text(&c, "IF(flag, 1, 2)", Some(r#"{"flag": false}"#)).as_deref(),
        Some("2")
    );
    assert_eq!(text(&c, "1/0", None).as_deref(), Some("#DIV/0!"));
    // A missing input: NULL out where the result depends on it.
    assert_eq!(text(&c, "x + 1", Some(r#"{"x": null}"#)), None);
    assert_eq!(
        text(&c, "IF(TRUE, 5, x)", Some(r#"{"x": null}"#)).as_deref(),
        Some("5")
    );
}

/// A column has NULLs: such a row is NULL, or what the formula says about a
/// missing value, whatever type the column's other rows have.
#[test]
fn calc_missing_inputs_of_any_type() {
    let c = Cache::default();
    let null = r#"{"x": null, "n": 2}"#;
    for (f, on_null, full, on_full) in [
        ("UPPER(x)", None, r#""ada""#, "ADA"),
        (r#"COALESCE(x, "none")"#, Some("none"), r#""ada""#, "ada"),
        ("IF(x, n, 0)", None, "true", "2"),
        ("NOT x", None, "true", "false"),
        ("x * n", None, "3", "6"),
    ] {
        // Both ways round: neither row's compiled formula serves the other.
        for _ in 0..2 {
            assert_eq!(text(&c, f, Some(null)).as_deref(), on_null, "{f}");
            let inputs = format!(r#"{{"x": {full}, "n": 2}}"#);
            assert_eq!(text(&c, f, Some(&inputs)).as_deref(), Some(on_full), "{f}");
        }
    }
    // With every input present, a type error is still one.
    for (f, inputs) in [("UPPER(x)", r#"{"x": 1}"#), ("IF(x, 1, 2)", r#"{"x": 1}"#)] {
        let e = c.calc(f, Some(inputs)).unwrap_err();
        assert!(e.contains("must be"), "{f}: {e}");
    }
}

/// DuckDB's `json_object` writes NaN and the infinities as words that are not
/// JSON. They are numbers, with the results `improv()` gives for them.
#[test]
fn calc_non_finite_inputs() {
    let c = Cache::default();
    let on = |f: &str, x: &str| text(&c, f, Some(&format!(r#"{{"x":{x},"s":"a"}}"#)));
    for (x, itself) in [("NaN", "NaN"), ("Infinity", "inf"), ("-Infinity", "-inf")] {
        assert_eq!(on("x", x).as_deref(), Some(itself));
        assert_eq!(on("x * 2", x).as_deref(), Some("#NUM!"));
        assert_eq!(on("IF(TRUE, 5, x) & s", x).as_deref(), Some("5a"));
    }
    assert_eq!(on("x > 10", "Infinity").as_deref(), Some("true"));
    // In a string they are text, also after an escaped quote or backslash.
    for (json, s) in [
        (r#"{"x": NaN, "s": "NaN"}"#, "NaN"),
        (r#"{"s": "\\", "x": NaN}"#, "\\"),
        (r#"{"s": "\", [Infinity] ", "x": NaN}"#, "\", [Infinity] "),
    ] {
        assert_eq!(text(&c, "s", Some(json)).as_deref(), Some(s), "{json}");
        assert_eq!(text(&c, "x", Some(json)).as_deref(), Some("NaN"), "{json}");
    }
}

#[test]
fn calc_errors() {
    let c = Cache::default();
    for (f, inputs, want) in [
        ("1 +", None, "improv_calc: parse error"),
        ("1e999", None, "number out of range"),
        ("y + 1", Some(r#"{"x": 1}"#), "unknown"),
        ("SUM(x OVER T)", Some(r#"{"x": 1}"#), "improv_calc"),
        ("1", Some("{nope"), "not valid JSON"),
        ("1", Some(r#"{"x": 1NaN}"#), "not valid JSON"),
        ("1", Some(r#"{"x": NaN, "y": [1]}"#), "not valid JSON"),
        ("1", Some("[1, 2]"), "must be a JSON object"),
        ("1", Some(r#"{"x": [1]}"#), "array or object"),
        ("LEN(1, 2, 3)", None, "improv_calc"),
    ] {
        let e = c.calc(f, inputs).unwrap_err();
        assert!(e.contains(want), "{f}: {e}");
    }
    assert_eq!(c.len(), 0, "compile errors are not cached");
}

#[test]
fn calc_cache() {
    let c = Cache::new(2);
    let x = |v: i32| format!(r#"{{"x": {v}}}"#);
    assert_eq!(text(&c, "x * 2", Some(&x(1))).as_deref(), Some("2"));
    assert_eq!(text(&c, "x * 2", Some(&x(5))).as_deref(), Some("10"));
    assert_eq!(c.len(), 1, "same formula and input shape: one entry");
    // Same name, other type: a separate compile.
    assert_eq!(
        text(&c, "x & \"\"", Some(r#"{"x": "a"}"#)).as_deref(),
        Some("a")
    );
    assert_eq!(c.len(), 2);
    // Full: cleared, then the new one is cached.
    assert_eq!(text(&c, "x + 1", Some(&x(1))).as_deref(), Some("2"));
    assert_eq!(c.len(), 1);
}

#[test]
fn calc_numbers() {
    assert_eq!(calc::number(&CellValue::num(1.5)), Some(1.5));
    assert_eq!(calc::number(&CellValue::Bool(true)), Some(1.0));
    assert_eq!(calc::number(&CellValue::Date(0)), Some(25_569.0));
    assert_eq!(calc::number(&CellValue::Text("a".into())), None);
    assert_eq!(calc::number(&CellValue::Err(1)), None);
    // A date-typed input is declared as a date.
    let inputs = vec![("d".to_string(), Some(CellValue::Date(86_400_000)))];
    let c = calc::compile("YEAR(d)", &inputs).unwrap();
    assert_eq!(c.eval(&inputs).unwrap(), Some(CellValue::num(1970.0)));
}

#[test]
fn calc_threads() {
    let c = std::sync::Arc::new(Cache::default());
    let handles: Vec<_> = (0..8)
        .map(|t| {
            let c = c.clone();
            std::thread::spawn(move || {
                for i in 0..200 {
                    let v = c
                        .calc("x * 2 + t", Some(&format!(r#"{{"x": {i}, "t": {t}}}"#)))
                        .unwrap()
                        .unwrap();
                    assert_eq!(calc::number(&v), Some(f64::from(i * 2 + t)));
                }
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(c.len(), 1);
}

/// The inputs' key order never changes a result: input i is measure i+1 in
/// whatever order serde_json's map yields (sorted, or the document's when a
/// crate in the build turns on `preserve_order`), for compiling and for
/// evaluating alike.
#[test]
fn input_key_order_does_not_change_a_result() {
    let c = Cache::new(16);
    for (a, b) in [
        (r#"{"x": 2, "y": 10}"#, r#"{"y": 10, "x": 2}"#),
        (r#"{"b": "hi", "a": 3}"#, r#"{"a": 3, "b": "hi"}"#),
    ] {
        for f in ["x - y", "y / x", "IF(a > 1, b, \"no\")"] {
            let one = c.calc(f, Some(a));
            assert_eq!(one, c.calc(f, Some(b)), "{f} over {a} and {b}");
        }
    }
    let one = calc::parse_inputs(Some(r#"{"y": 1, "x": 2}"#)).unwrap();
    let mut names: Vec<&str> = one.iter().map(|(n, _)| n.as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["x", "y"]);
}
