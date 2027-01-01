#![cfg_attr(coverage_nightly, coverage(off))]

use super::*;
use improv_core_model::{parse_expr, Filter, RefreshPolicy, View, ViewId};

const T: CategoryId = CategoryId(1);
const P: CategoryId = CategoryId(2);
const S: CategoryId = CategoryId(3);

/// Live: needs `IMPROV_TEST_PG` (a libpq DSN to a scratch database). Returns
/// a URL for a fresh, empty model named `name`.
fn live(name: &str) -> Option<String> {
    let Ok(dsn) = std::env::var("IMPROV_TEST_PG") else {
        println!("skipped: IMPROV_TEST_PG not set");
        return None;
    };
    let name = format!("t_{name}_{}", std::process::id());
    let url = format!("{dsn}?model={name}");
    let s = PgModelStore::open(&url).expect("open IMPROV_TEST_PG");
    let mut c = s.client;
    c.execute("DELETE FROM improv.model WHERE name = $1", &[&name])
        .unwrap();
    Some(url)
}

fn client() -> Client {
    let dsn = std::env::var("IMPROV_TEST_PG").unwrap();
    tls::connect(&dsn).map_err(|e| format!("{e:?}")).unwrap()
}

fn measure(id: u32, name: &str, cats: &[CategoryId], kind: MeasureKind) -> Measure {
    Measure {
        id: MeasureId(id),
        name: Name(name.into()),
        value_type: ValueType::Number,
        categories: cats.to_vec(),
        kind,
        description: None,
        format: None,
    }
}

/// The 3-D demo: Time x Product x Scenario; Price, Quantity inputs; Revenue,
/// Total derived; two views; a meta blob (external fn + call + scenario +
/// sql source).
fn sample() -> Model {
    let mut m = Model::new();
    m.add_category(T, "Time");
    m.add_category(P, "Product");
    m.add_category(S, "Scenario");
    for (i, q) in ["Q1", "Q2", "Q3", "Q4"].iter().enumerate() {
        m.add_item(ItemId(10 + i as u32), T, *q);
    }
    m.add_item(ItemId(20), P, "Widget");
    m.add_item(ItemId(21), P, "Gadget");
    m.add_item(ItemId(30), S, "Plan");
    m.add_item(ItemId(31), S, "Actual");
    let mut price = measure(100, "Price", &[T, P, S], MeasureKind::Input);
    price.description = Some("Unit price".into());
    m.add_measure(price);
    m.add_measure(measure(101, "Quantity", &[T, P, S], MeasureKind::Input));
    let rev = parse_expr(&m, "Price * Quantity").unwrap();
    m.add_measure(measure(
        102,
        "Revenue",
        &[T, P, S],
        MeasureKind::Derived(rev),
    ));
    let total = parse_expr(&m, "SUM(Revenue OVER Time)").unwrap();
    m.add_measure(measure(103, "Total", &[P, S], MeasureKind::Derived(total)));
    let mut flag = measure(104, "Launched", &[P], MeasureKind::Input);
    flag.value_type = ValueType::Boolean;
    m.add_measure(flag);
    let mut note = measure(105, "Note", &[P], MeasureKind::Input);
    note.value_type = ValueType::Text;
    m.add_measure(note);
    let mut when = measure(106, "Ship", &[P], MeasureKind::Input);
    when.value_type = ValueType::DateTime;
    m.add_measure(when);
    let mut tier = measure(107, "Tier", &[P], MeasureKind::Input);
    tier.value_type = ValueType::Enum;
    m.add_measure(tier);
    for q in 0..4 {
        for p in 0..2 {
            for s in 0..2 {
                let c = Coordinate::from_pairs([
                    (T, ItemId(10 + q)),
                    (P, ItemId(20 + p)),
                    (S, ItemId(30 + s)),
                ]);
                m.set_input(
                    MeasureId(100),
                    c.clone(),
                    Value::Number(f64::from(10 + 10 * p + q + s)),
                );
                m.set_input(
                    MeasureId(101),
                    c,
                    Value::Number(f64::from(100 - 50 * p + 10 * q - 5 * s)),
                );
            }
        }
    }
    let w = Coordinate::from_pairs([(P, ItemId(20))]);
    m.set_input(MeasureId(104), w.clone(), Value::Boolean(true));
    m.set_input(MeasureId(105), w.clone(), Value::Text("hot".into()));
    let dt = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z").unwrap();
    m.set_input(
        MeasureId(106),
        w.clone(),
        Value::DateTime(dt.with_timezone(&chrono::Utc)),
    );
    m.set_input(MeasureId(107), w.clone(), Value::Enum(2));
    for (id, name, mid) in [(1, "Revenue by quarter", 102), (2, "Price plan", 100)] {
        m.add_view(View {
            id: ViewId(id),
            name: Name(name.into()),
            measure: MeasureId(mid),
            axis_order: vec![T, P, S],
            n_rows: 1,
            n_cols: 1,
            page_items: vec![(S, ItemId(30))],
            filters: vec![Filter {
                category: P,
                items: vec![ItemId(20)],
            }],
            rect: Default::default(),
            placements: vec![],
        });
    }
    m.lambdas.insert(
        3,
        improv_core_model::NamedLambda {
            name: "Ident".into(),
            params: vec!["x".into()],
            body: improv_core_model::Expr::Ref(
                improv_core_model::functions::lambda_param(0),
                Default::default(),
            ),
        },
    );
    m.external_fns.insert(
        "double".into(),
        ExternalFn {
            name: "double".into(),
            language: improv_core_model::Language::Pure,
            body: "return args[0] * 2".into(),
            arg_types: vec![ValueType::Number],
            return_type: ValueType::Number,
            pure: true,
        },
    );
    m.external_calls.insert(
        MeasureId(105),
        ExternalCall {
            func: "double".into(),
            arg_measures: vec![MeasureId(100)],
            refresh_policy: RefreshPolicy::Manual,
        },
    );
    m.add_scenario(Scenario {
        id: ScenarioId(1),
        name: Name("High price".into()),
        overrides: [((MeasureId(100), w), Value::Number(99.0))]
            .into_iter()
            .collect(),
    });
    m
}

#[test]
fn save_load_round_trips_the_3d_model() {
    let Some(url) = live("roundtrip") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    assert_eq!(s.loaded_tx(), None);
    let m = sample();
    s.save_model(&m).unwrap();
    assert_eq!(s.loaded_tx(), Some(1));
    assert_eq!(s.tx_high_water().unwrap(), 1);
    let loaded = PgModelStore::open(&url).unwrap().load_model().unwrap();
    assert_eq!(loaded, m);

    // Re-save after edits: deleted rows go, version bumps, still equal.
    let mut m2 = loaded;
    m2.measures.remove(&MeasureId(107));
    m2.inputs.retain(|(mid, _), _| mid.0 != 107);
    m2.views.remove(&ViewId(2));
    m2.items.remove(&ItemId(31));
    m2.categories
        .get_mut(&S)
        .unwrap()
        .items
        .retain(|i| i.0 != 31);
    m2.inputs.retain(|(_, c), _| c.get(S) != Some(ItemId(31)));
    m2.scenarios.clear();
    let mut s = PgModelStore::open(&url).unwrap();
    s.load_model().unwrap();
    s.save_model(&m2).unwrap();
    assert_eq!(s.loaded_tx(), Some(2));
    assert_eq!(s.reload_model().unwrap(), m2);
}

/// Doubles of every size and digit count load back as they were saved,
/// unbound and from a float8 column, where an edit's guard compares the
/// loaded value with the column's.
#[test]
fn doubles_round_trip_exactly() {
    let Some(url) = live("doubles") else { return };
    let table = format!("doubles_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    let fixed = [
        f64::MAX,
        f64::MIN,
        f64::MIN_POSITIVE,
        5e-324,
        0.1 + 0.2,
        1e22,
    ];
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    // Random bit patterns, and what people type: 16 or 17 digits near 1000.
    let random = (0..2000).map(|i| match i % 2 {
        0 => f64::from_bits(rng.below(u64::MAX)),
        _ => rng.below(1 << 53) as f64 / (1u64 << 53) as f64 * 1000.0,
    });
    m.add_measure(measure(103, "Loose", &[T], MeasureKind::Input));
    let mut want = Vec::new();
    for (i, v) in (0..).zip(fixed.into_iter().chain(random).filter(|v| v.is_finite())) {
        m.add_item(ItemId(1000 + i), T, format!("v{i}"));
        let bound = Coordinate::from_pairs([(T, ItemId(1000 + i)), (P, ItemId(20))]);
        want.push((
            (
                MeasureId(103),
                Coordinate::from_pairs([(T, ItemId(1000 + i))]),
            ),
            v,
        ));
        want.push(((PRICE, bound), v));
    }
    for (k, v) in &want {
        m.inputs.insert(k.clone(), Value::Number(*v));
    }
    s.save_model(&m).unwrap();
    let mut back = s.load_model().unwrap();
    for (k, v) in &want {
        let got = back.inputs[k].as_number().unwrap();
        assert_eq!(
            got.to_bits(),
            v.to_bits(),
            "{k:?}: saved {v:e}, loaded {got:e}"
        );
    }
    // Every bound cell can be edited: none counts as changed in SQL.
    for (k, _) in &want {
        back.inputs.insert(k.clone(), Value::Number(1.0));
    }
    s.save_model(&back).unwrap();
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// The columns of [`wide_model`]'s table, each with the measure bound to it.
const WIDE: [(u32, &str, &str); 6] = [
    (100, "n", "numeric"),
    (101, "b", "bigint"),
    (102, "i", "int"),
    (103, "r", "real"),
    (104, "p", "numeric(10,2)"),
    (105, "w", "numeric(25,20)"),
];

/// A model over `table`, whose row per product `k` has a number column of
/// every kind, and the model loaded from it.
fn wide_model(url: &str, table: &str, rows: &str) -> (PgModelStore, Model) {
    let cols: Vec<String> = WIDE.iter().map(|(_, c, t)| format!("{c} {t}")).collect();
    client()
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; \
             CREATE TABLE {table} (k text PRIMARY KEY, {}); INSERT INTO {table} VALUES {rows}",
            cols.join(", ")
        ))
        .unwrap();
    let mut s = PgModelStore::open(url).unwrap();
    let mut m = Model::new();
    m.add_category(P, "Product");
    for (id, name, _) in WIDE {
        m.add_measure(measure(id, name, &[P], MeasureKind::Input));
    }
    s.save_model(&m).unwrap();
    for (id, col, _) in WIDE {
        let q = "INSERT INTO improv.binding(model_id, measure_id, rel, value_col, dim_cols) \
                 VALUES ($1, $2, $3::text::regclass, $4, '{\"Product\":\"k\"}')";
        (s.client
            .execute(q, &[&s.model_id, &i64::from(id), &table, &col]))
        .unwrap();
    }
    let m = s.load_model().unwrap();
    (s, m)
}

/// The cell of `wide_model`'s column `col` at product `k`.
fn wide_cell(m: &Model, col: &str, k: &str) -> (MeasureId, Coordinate) {
    let item = m.items.values().find(|i| i.name.0 == k).unwrap().id;
    let id = WIDE.iter().find(|w| w.1 == col).unwrap().0;
    (MeasureId(id), Coordinate::from_pairs([(P, item)]))
}

/// The largest value of each of [`WIDE`]'s columns but the first.
fn nines() -> String {
    let n = "9".repeat(30);
    format!(
        "{n}, {}, {}, {}, 99999999.99, 99999.{}",
        i64::MAX,
        i32::MAX,
        f32::MAX,
        &n[..20]
    )
}

/// A bound number with more digits than a double holds can be edited: the
/// guard compares what the row reads as. The rows that were not edited keep
/// every digit, and a value SQL changed to one that reads differently is
/// still a conflict.
#[test]
fn a_bound_number_past_a_doubles_digits_is_edited() {
    let Some(url) = live("wide") else { return };
    let table = format!("wide_{}", std::process::id());
    let row = "0.33333333333333333333, 9007199254740993, 7, 0.1, 1.25, 0.12345678901234567891";
    let rows = format!(
        "('a', {row}), ('b', {row}), ('c', {row}), ('d', {n}), ('e', {n})",
        n = nines()
    );
    let (mut s, mut m) = wide_model(&url, &table, &rows);
    let text = |k: &str| -> String {
        let q = format!("SELECT (n, b, i, r, p, w)::text FROM {table} WHERE k = $1");
        client().query_one(&q, &[&k]).unwrap().get(0)
    };
    let sql = |q: &str| client().batch_execute(&q.replace("$t", &table)).unwrap();
    let untouched = text("b");
    assert_eq!(untouched, format!("({})", row.replace(", ", ",")));
    for (_, col, _) in WIDE {
        m.inputs.insert(wide_cell(&m, col, "a"), Value::Number(5.0));
    }
    s.save_model(&m).unwrap();
    assert_eq!(text("a"), "(5,5,5,5,5.00,5.00000000000000000000)");
    assert_eq!(text("b"), untouched);

    // Read rounded up to a number the column itself cannot hold: edited, and
    // still a conflict once SQL changed it.
    sql("UPDATE $t SET b = 5 WHERE k = 'e'");
    let at = wide_cell(&m, "b", "e");
    let was = m.inputs.insert(at.clone(), Value::Number(6.0)).unwrap();
    let e = s.save_cells(&m, std::slice::from_ref(&at)).unwrap_err();
    assert!(matches!(e, StoreError::Conflict(_)), "{e}");
    m.inputs.insert(at, was);
    for (_, col, _) in WIDE {
        let at = wide_cell(&m, col, "d");
        m.inputs.insert(at.clone(), Value::Number(5.0));
        s.save_cells(&m, &[at])
            .unwrap_or_else(|e| panic!("{col}: {e}"));
    }
    assert_eq!(text("d"), text("a"));

    // Other digits that read as the same number are no change; any other
    // number is one, whatever the column.
    sql("UPDATE $t SET n = 0.33333333333333333334, b = 9007199254740992 WHERE k = 'b'");
    for col in ["n", "b"] {
        m.inputs.insert(wide_cell(&m, col, "b"), Value::Number(6.0));
        s.save_cells(&m, &[wide_cell(&m, col, "b")]).unwrap();
    }
    sql(
        "UPDATE $t SET n = 0.3333333333333334, b = 9007199254740994, i = 8, r = 0.2, \
         p = 1.26, w = 0.1234567890123457 WHERE k = 'c'",
    );
    let theirs = text("c");
    for (_, col, _) in WIDE {
        let at = wide_cell(&m, col, "c");
        let was = m.inputs.insert(at.clone(), Value::Number(6.0)).unwrap();
        let e = s.save_cells(&m, std::slice::from_ref(&at)).unwrap_err();
        assert!(matches!(e, StoreError::Conflict(_)), "{col}: {e}");
        m.inputs.insert(at, was);
    }
    assert_eq!(text("c"), theirs);

    // A column that rounds what it is given: the cell can be edited again,
    // one whose row the first save made too.
    m.add_item(ItemId(900), P, "new");
    for (i, v) in [1.239, 1.241, 0.123456789].into_iter().enumerate() {
        for (col, k) in [("r", "a"), ("p", "a"), ("p", "new")] {
            let at = wide_cell(&m, col, k);
            m.inputs.insert(at.clone(), Value::Number(v));
            match i {
                0 => s.save_model(&m).unwrap(),
                _ => s.save_cells(&m, &[at]).unwrap(),
            }
        }
    }
    assert_eq!(text("a"), "(5,5,5,0.12345679,0.12,5.00000000000000000000)");
    assert_eq!(text("new"), "(,,,,0.12,)");

    // Without a snapshot every cell is written, but for those that read the
    // same already.
    sql("DELETE FROM $t WHERE k = 'e'; \
         UPDATE $t SET n = 0.33333333333333333333 WHERE k = 'c'");
    let m = s.load_model().unwrap();
    s.set_snapshot(None);
    s.save_model(&m).unwrap();
    assert!(
        text("c").starts_with("(0.33333333333333333333,"),
        "{}",
        text("c")
    );
    sql("DROP TABLE $t");
}

/// A whole number of any size is written as digits an integer column takes.
/// One the column cannot hold is refused, and the message names its cell.
#[test]
fn whole_numbers_past_2_to_the_53_reach_integer_columns() {
    let Some(url) = live("whole") else { return };
    let table = format!("whole_{}", std::process::id());
    let (mut s, mut m) = wide_model(
        &url,
        &table,
        "('a', 1, 1, 1, 1, 1, 1), ('z', 1, 1, 1, 1, 1, 1)",
    );
    let big = [
        (9007199254740992.0, "9007199254740992"),
        (-9007199254740994.0, "-9007199254740994"),
        (9999999999999998.0, "9999999999999998"),
        (1e16, "10000000000000000"),
        // As it was typed, not all the digits of the double.
        (1234567890123456800.0, "1234567890123456800"),
        (i64::MIN as f64, "-9223372036854775808"),
        // What the largest bigint reads as: one past it, as a double.
        (i64::MAX as f64, "9223372036854775807"),
    ];
    for (v, want) in big {
        for col in ["b", "n"] {
            let at = wide_cell(&m, col, "a");
            m.inputs.insert(at.clone(), Value::Number(v));
            s.save_cells(&m, &[at])
                .unwrap_or_else(|e| panic!("{v} in {col}: {e}"));
        }
        let q = format!("SELECT b::text, n::text FROM {table} WHERE k = 'a'");
        let r = client().query_one(&q, &[]).unwrap();
        assert_eq!((r.get(0), r.get(1)), (want, want));
        assert_eq!(s.load_model().unwrap(), m, "{v}");
    }
    for (col, v) in [
        ("b", 1e19),
        ("b", 2.5),
        ("i", 2.5),
        ("i", 1e10),
        ("i", 1234567890123456768.0),
        ("p", 1e10),
    ] {
        let mut bad = m.clone();
        let (a, z) = (wide_cell(&m, col, "a"), wide_cell(&m, col, "z"));
        bad.inputs.insert(z.clone(), Value::Number(v));
        let refused = |e: StoreError, cell: &str| {
            let named = e
                .to_string()
                .starts_with(&format!("{col}{cell} does not fit "));
            assert!(matches!(e, StoreError::Refused(_)) && named, "{v}: {e}");
        };
        refused(
            s.save_cells(&bad, std::slice::from_ref(&z)).unwrap_err(),
            "[z]",
        );
        // Among others too, where Postgres quotes the value.
        bad.inputs.insert(a.clone(), Value::Number(3.0));
        let cell = if col == "p" {
            ", one of 2 cells,"
        } else {
            "[z]"
        };
        refused(s.save_cells(&bad, &[a, z]).unwrap_err(), cell);
    }
    assert_eq!(s.load_model().unwrap(), m, "nothing was written");
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// A numeric past the range of a double loads as #NUM!, as an infinity does,
/// and not at all as a number: the model opens, the value stays until the
/// cell is set, and the guard tells it from what SQL put there since. One
/// too small for a double is 0.
#[test]
fn a_bound_number_past_a_doubles_range_is_edited() {
    let Some(url) = live("range") else { return };
    let table = format!("range_{}", std::process::id());
    let rows = "('huge', 1e400, 1, 1, 1, 1, 1), ('low', -1e400, 1, 1, 1, 1, 1), \
                ('tiny', 1e-400, 1, 1, 1, 1, 1), ('nan', 'NaN', 1, 1, 'NaN', 1, 1)";
    let (mut s, mut m) = wide_model(&url, &table, rows);
    let num = Value::Error(ValueError::new(ValueErrorKind::Num));
    for (k, want) in [
        ("huge", &num),
        ("low", &num),
        ("nan", &num),
        ("tiny", &Value::Number(0.0)),
    ] {
        assert_eq!(&m.inputs[&wide_cell(&m, "n", k)], want, "{k}");
    }
    // Saves of other cells leave them be.
    m.inputs
        .insert(wide_cell(&m, "b", "huge"), Value::Number(2.0));
    s.save_model(&m).unwrap();
    let sql = |q: &str| client().batch_execute(&q.replace("$t", &table)).unwrap();
    let kept = format!("SELECT count(*) FROM {table} WHERE n IN (1e400, -1e400, 1e-400, 'NaN')");
    assert_eq!(client().query_one(&kept, &[]).unwrap().get::<_, i64>(0), 4);
    // A number in the place of an error, or an error in the place of a
    // number, is a change.
    sql("UPDATE $t SET n = 3 WHERE k = 'low'; UPDATE $t SET n = 1e400 WHERE k = 'tiny'");
    for (k, conflict) in [
        ("huge", false),
        ("nan", false),
        ("low", true),
        ("tiny", true),
    ] {
        let at = wide_cell(&m, "n", k);
        let was = m.inputs.insert(at.clone(), Value::Number(5.0)).unwrap();
        match s.save_cells(&m, std::slice::from_ref(&at)) {
            Ok(()) => assert!(!conflict, "{k}"),
            Err(e) => assert!(conflict && matches!(e, StoreError::Conflict(_)), "{k}: {e}"),
        }
        if conflict {
            m.inputs.insert(at, was);
        }
    }
    sql("DROP TABLE $t");
}

/// A NaN or an infinity in a bound column, and an unbound cell that an
/// earlier release saved as null, load as #NUM!. Other edits save around
/// them, and each can be given a number.
#[test]
fn a_number_that_is_not_finite_loads_as_an_error_cell() {
    let Some(url) = live("notfinite") else { return };
    let table = format!("notfinite_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    m.add_measure(measure(103, "Loose", &[P], MeasureKind::Input));
    let loose = (MeasureId(103), Coordinate::from_pairs([(P, ItemId(20))]));
    m.inputs.insert(loose.clone(), Value::Number(1.0));
    s.save_model(&m).unwrap();
    client()
        .batch_execute(&format!(
            "UPDATE {table} SET price = 'NaN' WHERE quarter = 'Q1' AND product = 'Widget'; \
             UPDATE {table} SET price = '-Infinity' WHERE quarter = 'Q2'; \
             UPDATE improv.cell SET value = 'null' WHERE model_id = {}",
            s.model_id
        ))
        .unwrap();
    let mut m = s.load_model().unwrap();
    let odd = [
        loose,
        (PRICE, at(&m, "Q1", "Widget")),
        (PRICE, at(&m, "Q2", "Widget")),
    ];
    for k in &odd {
        assert_eq!(
            m.inputs[k],
            Value::Error(ValueError::new(ValueErrorKind::Num)),
            "{k:?}"
        );
    }
    // A save of another cell leaves them alone, whole or incremental.
    m.set_input(PRICE, at(&m, "Q1", "Gadget"), Value::Number(21.0));
    s.save_model(&m).unwrap();
    assert_eq!(s.load_model().unwrap(), m);
    for k in &odd {
        m.inputs.insert(k.clone(), Value::Number(5.0));
        s.save_cells(&m, std::slice::from_ref(k)).unwrap();
    }
    assert_eq!(s.load_model().unwrap(), m);
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// A cell whose stored value is not of its measure's type loads as #VALUE!:
/// the model opens, the row stays as it is until the cell is set, and
/// setting or clearing it works.
#[test]
fn a_cell_of_another_type_loads_as_an_error_cell() {
    let Some(url) = live("mistyped") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    let good = sample();
    s.save_model(&good).unwrap();
    let mid = s.model_id;
    let widget = Coordinate::from_pairs([(P, ItemId(20))]);
    let error = Value::Error(ValueError::new(ValueErrorKind::TypeMismatch));
    for (id, json) in [(104, "5"), (106, "5"), (107, "-1"), (104, "null")] {
        let key = (MeasureId(id), widget.clone());
        let stored = || -> String {
            client()
                .query_one(
                    "SELECT value::text FROM improv.cell WHERE model_id = $1 AND measure_id = $2",
                    &[&mid, &i64::from(id)],
                )
                .unwrap()
                .get(0)
        };
        client()
            .execute(
                "UPDATE improv.cell SET value = $3::text::jsonb \
                 WHERE model_id = $1 AND measure_id = $2",
                &[&mid, &i64::from(id), &json],
            )
            .unwrap();
        let mut want = good.clone();
        want.inputs.insert(key.clone(), error.clone());
        let mut m = s.load_model().unwrap();
        assert_eq!(m, want, "{id}: {json}");
        s.save_model(&m).unwrap();
        assert_eq!(stored(), json, "a save of the rest leaves it alone");

        m.inputs.insert(key.clone(), good.inputs[&key].clone());
        s.save_cells(&m, &[key]).unwrap();
        assert_eq!(s.load_model().unwrap(), good);
    }
}

/// H1-22: a measure's number format round-trips in `improv.measure.format`
/// (NULL for General) through save_model and save_changes. A value this
/// release cannot read loads as General. A catalog without the column (an
/// older pg_improv's) loads every measure as General and refuses to save a
/// format, saying why.
#[test]
fn number_formats_live_in_improv_measure() {
    use improv_core_model::NumberFormat;
    let Some(url) = live("format") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    assert!(s.has_format, "CATALOG_SQL makes the column");
    let mut m = sample();
    let two = NumberFormat {
        decimals: Some(2),
        grouping: true,
    };
    m.measures.get_mut(&MeasureId(102)).unwrap().format = Some(two);
    s.save_model(&m).unwrap();
    let back = PgModelStore::open(&url).unwrap().load_model().unwrap();
    assert_eq!(back, m);
    let mid = s.model_id;
    let mut c = client();
    let stored = |c: &mut Client| -> Vec<Option<String>> {
        c.query(
            "SELECT format::text FROM improv.measure WHERE model_id = $1 ORDER BY id",
            &[&mid],
        )
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
    };
    let formats = stored(&mut c);
    assert_eq!(
        formats[2].as_deref(),
        Some(r#"{"decimals": 2, "grouping": true}"#)
    );
    assert!(formats
        .iter()
        .enumerate()
        .all(|(i, f)| i == 2 || f.is_none()));

    // Back to General: NULL again, through the incremental save.
    s.load_model().unwrap();
    m.measures.get_mut(&MeasureId(102)).unwrap().format = None;
    s.save_changes(&m, &[], true).unwrap();
    assert!(stored(&mut c).iter().all(Option::is_none));

    // A later release's format (more fields) reads; one that does not
    // read as a format at all is General.
    c.execute(
        "UPDATE improv.measure SET format = '{\"decimals\": 1, \"percent\": true}' \
         WHERE model_id = $1 AND id = 100",
        &[&mid],
    )
    .unwrap();
    c.execute(
        "UPDATE improv.measure SET format = '\"percent\"' WHERE model_id = $1 AND id = 101",
        &[&mid],
    )
    .unwrap();
    let back = PgModelStore::open(&url).unwrap().load_model().unwrap();
    let one = NumberFormat {
        decimals: Some(1),
        grouping: false,
    };
    assert_eq!(back.measures[&MeasureId(100)].format, Some(one));
    assert_eq!(back.measures[&MeasureId(101)].format, None);

    // Without the column (as under pg_improv 0.11): General on load, and a
    // format is refused, writing nothing.
    let mut old = PgModelStore::open(&url).unwrap();
    old.has_format = false;
    let loaded = old.load_model().unwrap();
    assert!(loaded.measures.values().all(|m| m.format.is_none()));
    old.save_model(&loaded).unwrap();
    let mut with = loaded.clone();
    with.measures.get_mut(&MeasureId(102)).unwrap().format = Some(two);
    let e = old.save_model(&with).unwrap_err();
    assert!(e.to_string().contains("no format column"), "{e}");
    assert_eq!(
        stored(&mut c)[0].as_deref(),
        Some(r#"{"percent": true, "decimals": 1}"#),
        "a save without the column leaves the column alone"
    );
}

#[test]
fn load_partial_loads_only_the_closure_cells() {
    let Some(url) = live("partial") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    s.save_model(&sample()).unwrap();
    let p = s.load_partial(&[MeasureId(102)]).unwrap();
    assert_eq!(p.measures.len(), 8);
    assert!(p.inputs.keys().all(|(m, _)| m.0 == 100 || m.0 == 101));
    assert_eq!(p.inputs.len(), 32);
    assert!(s.load_partial(&[]).unwrap().inputs.is_empty());
}

/// The save that drops a measure names the cells it had, and is no reason
/// to refuse it. Setting a cell of a measure nobody saved still is.
#[test]
fn a_measure_is_dropped_with_the_cells_it_had() {
    let Some(url) = live("drop_cells") else {
        return;
    };
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = sample();
    s.save_model(&m).unwrap();
    let price = MeasureId(100);
    let had = m.measures.remove(&price).unwrap();
    let (gone, kept): (Vec<_>, Vec<_>) = m.inputs.drain().partition(|((id, _), _)| *id == price);
    m.inputs = kept.into_iter().collect();
    m.measures.retain(|_, x| !x.is_derived());
    let cells: Vec<_> = gone.iter().map(|(k, _)| k.clone()).collect();
    assert!(!cells.is_empty());
    s.save_changes(&m, &cells, true).unwrap();
    assert_eq!(s.load_model().unwrap(), m);

    m.measures.insert(price, had);
    m.inputs.extend(gone);
    let e = s.save_changes(&m, &cells, false).unwrap_err().to_string();
    assert!(e.contains("measure 100, which is not saved"), "{e}");
}

/// A partial load reads only the bound columns its measures need.
#[test]
fn load_partial_skips_the_bound_columns_it_does_not_need() {
    let Some(url) = live("partial_bound") else {
        return;
    };
    let table = format!("partial_bound_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let p = s.load_partial(&[MeasureId(100)]).unwrap();
    assert_eq!(p.inputs.len(), 3, "the three prices");
    assert!(p.inputs.keys().all(|(m, _)| m.0 == 100));
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

#[test]
fn concurrent_writers_conflict() {
    let Some(url) = live("conflict") else { return };
    let mut a = PgModelStore::open(&url).unwrap();
    let mut b = PgModelStore::open(&url).unwrap();
    let m = a.load_model().unwrap();
    b.load_model().unwrap();
    a.save_model(&m).unwrap();
    let e = b.save_model(&m).unwrap_err();
    assert!(matches!(e, StoreError::Conflict(_)), "{e}");
    assert!(e.to_string().contains("reload and retry"));
    // Reload and retry wins; carrying a token across handles works too.
    b.reload_model().unwrap();
    b.save_model(&m).unwrap();
    let mut c = PgModelStore::open(&url).unwrap();
    c.set_loaded_tx(a.loaded_tx());
    assert!(matches!(c.save_model(&m), Err(StoreError::Conflict(_))));
    c.set_loaded_tx(None);
    c.save_model(&m).unwrap();
}

#[test]
fn unbound_cells_live_in_improv_cell() {
    let Some(url) = live("cells") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = sample();
    s.save_model(&m).unwrap();
    let n = |s: &mut PgModelStore| -> i64 {
        s.client
            .query_one(
                "SELECT count(*) FROM improv.cell WHERE model_id = $1",
                &[&s.model_id],
            )
            .unwrap()
            .get(0)
    };
    assert_eq!(n(&mut s), m.inputs.len() as i64);
    let c = Coordinate::from_pairs([(P, ItemId(20))]);
    m.inputs.remove(&(MeasureId(104), c.clone()));
    m.set_input(MeasureId(105), c, Value::Text("cold".into()));
    s.save_model(&m).unwrap();
    assert_eq!(n(&mut s), m.inputs.len() as i64);
    assert_eq!(s.load_model().unwrap().inputs, m.inputs);
}

/// A model over a `sales` fact table: Price and Quantity bound to columns.
fn bound_model(url: &str, table: &str) -> PgModelStore {
    let mut c = client();
    c.batch_execute(&format!(
        "DROP TABLE IF EXISTS {table}; \
         CREATE TABLE {table} (quarter text, product text, price float8, qty int, \
                               PRIMARY KEY (quarter, product)); \
         INSERT INTO {table} VALUES ('Q1','Widget',10,100), ('Q2','Widget',11,110), \
                                    ('Q1','Gadget',20,NULL)"
    ))
    .unwrap();
    let mut s = PgModelStore::open(url).unwrap();
    let mut m = Model::new();
    m.add_category(T, "Time");
    m.add_category(P, "Product");
    m.add_item(ItemId(20), P, "Widget");
    m.add_measure(measure(100, "Price", &[T, P], MeasureKind::Input));
    m.add_measure(measure(101, "Quantity", &[T, P], MeasureKind::Input));
    let rev = parse_expr(&m, "Price * Quantity").unwrap();
    m.add_measure(measure(102, "Revenue", &[T, P], MeasureKind::Derived(rev)));
    s.save_model(&m).unwrap();
    for (mid, col) in [(100i64, "price"), (101, "qty")] {
        s.client
            .execute(
                "INSERT INTO improv.binding(model_id, measure_id, rel, value_col, dim_cols) \
                 VALUES ($1, $2, $3::text::regclass, $4, \
                         '{\"Time\":\"quarter\",\"Product\":\"product\"}')",
                &[&s.model_id, &mid, &table, &col],
            )
            .unwrap();
    }
    s
}

/// Two clients loading one bound model at once, with dimension values no
/// item exists for yet, get identical ids: `improv.mint_items` mints each
/// value once (`item_name_uniq` holds) and does not bump the version.
#[test]
fn concurrent_loads_mint_identical_item_ids() {
    let Some(url) = live("mint") else { return };
    let table = format!("sales_mint_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut c = client();
    c.execute(
        &format!("INSERT INTO {table} SELECT 'Q' || q, 'P' || p, 1, 1 FROM generate_series(3, 40) q, generate_series(1, 20) p"),
        &[],
    )
    .unwrap();
    let before = s.tx_high_water().unwrap();
    let ids = |m: &Model| -> Vec<(u32, u32, String)> {
        let mut v: Vec<_> = m
            .items
            .values()
            .map(|i| (i.id.0, i.category.0, i.name.0.clone()))
            .collect();
        v.sort();
        v
    };
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
    let loads: Vec<_> = (0..2)
        .map(|_| {
            let (url, barrier) = (url.clone(), barrier.clone());
            std::thread::spawn(move || {
                let mut s = PgModelStore::open(&url).unwrap();
                barrier.wait();
                s.load_model().unwrap()
            })
        })
        .collect();
    let models: Vec<Model> = loads.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(ids(&models[0]), ids(&models[1]));
    assert_eq!(models[0].inputs, models[1].inputs);
    assert_eq!(
        models[0].items.len(),
        1 + 40 + 21,
        "Widget, Q1..Q40, Gadget + P1..P20"
    );
    let dup: i64 = c
        .query_one(
            "SELECT count(*) - count(DISTINCT (category_id, name)) FROM improv.item \
             WHERE model_id = $1",
            &[&s.model_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(dup, 0);
    // Whole models: the order each category lists its items in, too.
    let again = s.load_model().unwrap();
    assert_eq!(again, models[0], "a reload re-mints nothing");
    assert_eq!(again, models[1]);
    assert_eq!(
        s.tx_high_water().unwrap(),
        before,
        "minting does not bump the version"
    );
}

#[test]
fn bound_measures_read_and_write_the_fact_table() {
    let Some(url) = live("bound") else { return };
    let table = format!("sales_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    let item = |m: &Model, c: CategoryId, n: &str| {
        m.items
            .values()
            .find(|i| i.category == c && i.name.0 == n)
            .unwrap()
            .id
    };
    // Widget kept its id; Q1, Q2, Gadget were minted by improv.mint_items
    // from column values, ordered by (category id, name), after the highest
    // existing id.
    assert_eq!(item(&m, P, "Widget"), ItemId(20));
    assert_eq!(
        [item(&m, T, "Q1"), item(&m, T, "Q2"), item(&m, P, "Gadget")],
        [ItemId(21), ItemId(22), ItemId(23)]
    );
    let (q1, q2, w, g) = (
        item(&m, T, "Q1"),
        item(&m, T, "Q2"),
        ItemId(20),
        item(&m, P, "Gadget"),
    );
    let at = |t, p| Coordinate::from_pairs([(T, t), (P, p)]);
    assert_eq!(m.inputs[&(MeasureId(100), at(q1, w))], Value::Number(10.0));
    assert_eq!(m.inputs[&(MeasureId(101), at(q2, w))], Value::Number(110.0));
    assert_eq!(m.inputs[&(MeasureId(100), at(q1, g))], Value::Number(20.0));
    // NULL value: no cell.
    assert!(!m.inputs.contains_key(&(MeasureId(101), at(q1, g))));
    assert_eq!(m.inputs.len(), 5);

    // A GUI-style edit + a new cell, then save: the fact table changes.
    m.set_input(MeasureId(100), at(q1, w), Value::Number(12.5));
    m.set_input(MeasureId(101), at(q1, g), Value::Number(7.0));
    m.add_item(ItemId(500), T, "Q3");
    m.set_input(MeasureId(100), at(ItemId(500), w), Value::Number(13.0));
    s.save_model(&m).unwrap();
    let rows: Vec<(String, String, Option<f64>, Option<i32>)> = client()
        .query(&format!("SELECT * FROM {table} ORDER BY 1, 2"), &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect();
    let row = |q: &str, p: &str, pr, qt| (q.to_string(), p.to_string(), pr, qt);
    assert_eq!(
        rows,
        [
            row("Q1", "Gadget", Some(20.0), Some(7)),
            row("Q1", "Widget", Some(12.5), Some(100)),
            row("Q2", "Widget", Some(11.0), Some(110)),
            row("Q3", "Widget", Some(13.0), None),
        ]
    );
    // Bound cells never land in improv.cell; minted items persist.
    let n: i64 = client()
        .query_one(
            "SELECT count(*) FROM improv.cell WHERE model_id = $1",
            &[&s.model_id],
        )
        .unwrap()
        .get(0);
    assert_eq!(n, 0);
    let again = s.load_model().unwrap();
    assert_eq!(again.inputs, m.inputs);
    assert_eq!(item(&again, T, "Q1"), q1);

    // NULL dimension: the row is ignored. Duplicate coordinate: an error.
    let mut c = client();
    c.batch_execute(&format!(
        "ALTER TABLE {table} DROP CONSTRAINT {table}_pkey; \
         ALTER TABLE {table} ALTER quarter DROP NOT NULL; \
         INSERT INTO {table} VALUES (NULL, 'Widget', 1, 1)"
    ))
    .unwrap();
    assert_eq!(s.load_model().unwrap().inputs, m.inputs);
    c.batch_execute(&format!(
        "INSERT INTO {table} VALUES ('Q1', 'Widget', 1, 1)"
    ))
    .unwrap();
    let e = s.load_model().unwrap_err();
    assert!(matches!(e, StoreError::Integrity(_)), "{e}");
    // A cell missing a bound dimension cannot be written.
    let mut bad = m.clone();
    bad.set_input(
        MeasureId(100),
        Coordinate::from_pairs([(T, q1)]),
        Value::Number(1.0),
    );
    bad.inputs.retain(|(mid, _), _| mid.0 == 100);
    s.set_loaded_tx(None);
    assert!(matches!(s.save_model(&bad), Err(StoreError::Integrity(_))));
    // A binding naming a category the model lacks.
    c.execute(
        "UPDATE improv.binding SET dim_cols = '{\"Nope\":\"quarter\"}' WHERE model_id = $1",
        &[&s.model_id],
    )
    .unwrap();
    assert!(matches!(s.load_model(), Err(StoreError::Integrity(_))));
    c.batch_execute(&format!("DROP TABLE {table} CASCADE"))
        .unwrap();
}

#[test]
fn corrupt_rows_are_integrity_errors() {
    let Some(url) = live("corrupt") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    s.save_model(&sample()).unwrap();
    let mid = s.model_id;
    let mut c = client();
    for (fix, undo) in [
        (
            "UPDATE improv.measure SET formula = NULL WHERE model_id = $1 AND id = 102",
            "DELETE FROM improv.measure WHERE model_id = $1 AND id = 102",
        ),
        (
            "UPDATE improv.measure SET value_type = 'blob' WHERE model_id = $1 AND id = 100",
            "UPDATE improv.measure SET value_type = 'number' WHERE model_id = $1 AND id = 100",
        ),
        (
            "UPDATE improv.category SET id = 5000000000 WHERE model_id = $1 AND id = 1",
            "DELETE FROM improv.category WHERE model_id = $1 AND id = 5000000000",
        ),
        (
            "UPDATE improv.cell SET measure_id = 999 WHERE model_id = $1 AND measure_id = 101",
            "DELETE FROM improv.cell WHERE model_id = $1 AND measure_id = 999",
        ),
    ] {
        c.execute(fix, &[&mid]).unwrap();
        let e = s.load_model().unwrap_err();
        assert!(matches!(e, StoreError::Integrity(_)), "{fix}: {e}");
        c.execute(undo, &[&mid]).unwrap();
    }
    s.load_model().unwrap();
    // Formulas written as DSL text (by the extension) load too. (Restore the
    // rows the undo steps above deleted first.)
    s.set_loaded_tx(None);
    s.save_model(&sample()).unwrap();
    for text in ["Revenue = Price * Quantity", "Price * Quantity"] {
        c.execute(
            "UPDATE improv.measure SET formula = $2 WHERE model_id = $1 AND id = 102",
            &[&mid, &text],
        )
        .unwrap();
        assert_eq!(s.load_model().unwrap(), sample(), "{text}");
    }
    c.execute(
        "UPDATE improv.measure SET formula = 'Price * Nope' WHERE model_id = $1 AND id = 102",
        &[&mid],
    )
    .unwrap();
    assert!(matches!(s.load_model(), Err(StoreError::Integrity(_))));
    // DSL text past the formula limits (what `improv.define` could write
    // before them), bare and as `Target = expr`: the model opens, and that
    // measure alone is #REF! and says why.
    let deep = vec!["Price"; improv_core_model::MAX_FORMULA_DEPTH + 2].join(" + ");
    for text in [deep.clone(), format!("Revenue = {deep}")] {
        c.execute(
            "UPDATE improv.measure SET formula = $2 WHERE model_id = $1 AND id = 102",
            &[&mid, &text],
        )
        .unwrap();
        let m = s.load_model().unwrap();
        let rev = &m.measures[&MeasureId(102)];
        assert!(
            rev.description
                .as_deref()
                .is_some_and(|d| d.contains("past the formula limits")),
            "{:?}",
            rev.description
        );
        assert_eq!(
            m.measures[&MeasureId(100)],
            sample().measures[&MeasureId(100)]
        );
    }
    c.execute(
        "UPDATE improv.measure SET formula = 'Price' WHERE model_id = $1 AND id = 102",
        &[&mid],
    )
    .unwrap();
    // A meta blob of the wrong shape is a serde error.
    c.execute(
        "UPDATE improv.meta SET blob = '\"x\"' WHERE model_id = $1",
        &[&mid],
    )
    .unwrap();
    assert!(matches!(s.load_model(), Err(StoreError::Serde(_))));
}

/// Named LAMBDAs live in `improv.lambda` (JSON when this store writes them,
/// text when `improv.define` does); a model saved before the table keeps
/// its lambdas in the meta blob, and those still load.
#[test]
fn lambdas_live_in_improv_lambda() {
    let Some(url) = live("lambda") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = sample();
    s.save_model(&m).unwrap();
    let mid = s.model_id;
    let mut c = client();
    let rows = |c: &mut Client| -> Vec<(i64, String, String)> {
        c.query(
            "SELECT id, name, definition FROM improv.lambda WHERE model_id = $1 ORDER BY id",
            &[&mid],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2)))
        .collect()
    };
    let json = serde_json::to_string(&m.lambdas[&3]).unwrap();
    assert_eq!(rows(&mut c), vec![(3, "Ident".into(), json.clone())]);
    let blob: String = c
        .query_one(
            "SELECT blob::text FROM improv.meta WHERE model_id = $1",
            &[&mid],
        )
        .unwrap()
        .get(0);
    assert!(!blob.contains("lambdas"), "{blob}");

    // improv.define writes text, with a category parameter; a formula
    // written as text calls it; a save that leaves it alone keeps the text.
    let text = "Norm = LAMBDA(x, c, x / MAX(x OVER c))";
    c.execute(
        "INSERT INTO improv.lambda VALUES ($1, 4, 'Norm', $2)",
        &[&mid, &text],
    )
    .unwrap();
    c.execute(
        "INSERT INTO improv.measure VALUES ($1, 120, 'Share', 'number', 'derived', \
         'Share = Norm(Quantity, Time)', NULL, '{1,2,3}')",
        &[&mid],
    )
    .unwrap();
    s.set_loaded_tx(None);
    let mut got = s.load_model().unwrap();
    assert_eq!(got.lambdas[&4].params, ["x", "c"]);
    let MeasureKind::Derived(f) = &got.measures[&MeasureId(120)].kind else {
        panic!()
    };
    assert_eq!(
        f.expr,
        parse_expr(&got, "Norm(Quantity, Time)").unwrap().expr
    );
    got.lambdas.remove(&3);
    s.save_model(&got).unwrap();
    assert_eq!(rows(&mut c), vec![(4, "Norm".into(), text.into())]);
    assert_eq!(s.reload_model().unwrap().lambdas, got.lambdas);

    // The meta blob of a model saved before improv.lambda.
    m.lambdas.insert(
        7,
        improv_core_model::NamedLambda {
            name: "Old".into(),
            params: vec!["x".into()],
            body: improv_core_model::Expr::Literal(Value::Number(1.0)),
        },
    );
    c.execute("DELETE FROM improv.lambda WHERE model_id = $1", &[&mid])
        .unwrap();
    c.execute(
        "DELETE FROM improv.measure WHERE model_id = $1 AND id = 120",
        &[&mid],
    )
    .unwrap();
    let old = serde_json::json!({ "lambdas": m.lambdas }).to_string();
    c.execute(
        "UPDATE improv.meta SET blob = $2::text::jsonb WHERE model_id = $1",
        &[&mid, &old],
    )
    .unwrap();
    s.set_loaded_tx(None);
    let legacy = s.load_model().unwrap();
    assert_eq!(legacy.lambdas, m.lambdas);
    // Saving moves them into the table.
    s.save_model(&legacy).unwrap();
    assert_eq!(rows(&mut c).len(), 2);
    assert_eq!(s.reload_model().unwrap().lambdas, m.lambdas);
    // A row that does not parse is an integrity error naming it.
    c.execute(
        "UPDATE improv.lambda SET definition = 'X = LAMBDA(x, Nope(x))' WHERE model_id = $1 AND id = 7",
        &[&mid],
    )
    .unwrap();
    let e = s.load_model().unwrap_err();
    assert!(
        matches!(&e, StoreError::Integrity(m) if m.contains("lambda 7")),
        "{e}"
    );
}

#[test]
fn error_values_are_refused() {
    let Some(url) = live("errval") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = sample();
    m.set_input(
        MeasureId(100),
        Coordinate::from_pairs([(T, ItemId(10)), (P, ItemId(20)), (S, ItemId(30))]),
        Value::Error(improv_core_model::ValueError::new(
            improv_core_model::ValueErrorKind::TypeMismatch,
        )),
    );
    assert!(matches!(s.save_model(&m), Err(StoreError::Integrity(_))));
    // Rolled back: nothing was written.
    assert_eq!(s.tx_high_water().unwrap(), 0);
}

#[test]
fn url_needs_a_model_and_keeps_other_params() {
    let (c, m) = split_model_url("postgres://u@h/db?sslmode=disable&model=plan&x=1").unwrap();
    assert_eq!(
        (c.as_str(), m.as_str()),
        ("postgres://u@h/db?sslmode=disable&x=1", "plan")
    );
    let (c, m) = split_model_url("postgres://u@h/db?model=plan").unwrap();
    assert_eq!((c.as_str(), m.as_str()), ("postgres://u@h/db", "plan"));
    for bad in [
        "postgres://u@h/db",
        "postgres://u@h/db?model=",
        "postgres://h/db?x=1",
    ] {
        assert!(
            matches!(split_model_url(bad), Err(StoreError::Pg(_))),
            "{bad}"
        );
        assert!(PgModelStore::open(bad).is_err());
    }
}

/// The first contact with a database that has no catalog: `open_existing`
/// makes nothing, and clients that open it at once all get in.
#[test]
fn a_new_database_gets_its_catalog_once() {
    let Ok(dsn) = std::env::var("IMPROV_TEST_PG") else {
        println!("skipped: IMPROV_TEST_PG not set");
        return;
    };
    let db = format!("improv_new_{}", std::process::id());
    client()
        .batch_execute(&format!("CREATE DATABASE {db}"))
        .unwrap();
    let url = format!("{dsn} dbname={db}?model=plan");
    assert!(PgModelStore::open_existing(&url).unwrap().is_none());
    let made: Vec<i64> = std::thread::scope(|t| {
        let all: Vec<_> = (0..4)
            .map(|_| t.spawn(|| PgModelStore::open(&url).unwrap().model_id))
            .collect();
        all.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(made, [made[0]; 4], "one model");
    let mut s = PgModelStore::open_existing(&url).unwrap().unwrap();
    assert!(s.load_model().unwrap().measures.is_empty());
    drop(s);
    client()
        .batch_execute(&format!("DROP DATABASE {db} WITH (FORCE)"))
        .unwrap();
}

/// A URL's name is percent-decoded. A model an earlier release made under
/// the name as it was typed still opens, and a name nothing has is not a
/// model until `open` makes it.
#[test]
fn names_are_decoded_and_open_existing_makes_nothing() {
    let Some(url) = live("names") else { return };
    let url = url.replace("t_names", "t_my%20plan");
    let models = || -> Vec<String> {
        client()
            .query(
                "SELECT name FROM improv.model WHERE name LIKE 't_my%plan_' || $1 ORDER BY name",
                &[&std::process::id().to_string()],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    assert!(PgModelStore::open_existing(&url).unwrap().is_none());
    assert!(models().is_empty(), "nothing was made");
    let new = PgModelStore::open(&url).unwrap().model_id;
    let name = format!("t_my plan_{}", std::process::id());
    assert_eq!(models(), std::slice::from_ref(&name));
    let again = PgModelStore::open_existing(&url).unwrap().unwrap();
    assert_eq!(again.model_id, new);

    let typed = name.replace(' ', "%20");
    client()
        .execute("INSERT INTO improv.model(name) VALUES ($1)", &[&typed])
        .unwrap();
    let old = PgModelStore::open(&url).unwrap().model_id;
    assert_ne!(old, new, "the name as typed comes first");
    client()
        .execute(
            "DELETE FROM improv.model WHERE name IN ($1, $2)",
            &[&name, &typed],
        )
        .unwrap();
}

#[test]
fn open_reports_transport_errors_without_secrets() {
    for (bad, want) in [
        (
            "postgres://u@db.example.com/x?sslmode=allow&model=m",
            "unsupported sslmode",
        ),
        (
            "postgres://u@db.example.com/x?sslmode=verify-ca&model=m",
            "needs sslrootcert",
        ),
        ("not a url ===?model=m", "invalid"),
    ] {
        let e = PgModelStore::open(bad).err().unwrap().to_string();
        assert!(e.contains(want), "{bad}: {e}");
    }
    // Nothing listens on port 1: a connect error, with no DSN echoed.
    let e = PgModelStore::open("postgres://u:secret@127.0.0.1:1/x?model=m")
        .err()
        .unwrap()
        .to_string();
    assert!(e.contains("connect failed") && !e.contains("secret"), "{e}");
}

#[test]
fn value_codecs() {
    assert_eq!(ident("a\"b"), "\"a\"\"b\"");
    assert!(id32(-1).is_err());
    for vt in [
        ValueType::Number,
        ValueType::Boolean,
        ValueType::Text,
        ValueType::DateTime,
        ValueType::Enum,
    ] {
        assert_eq!(vt_parse(vt_name(vt)).unwrap(), vt);
    }
    use serde_json::json as j;
    assert_eq!(
        json_to_value(ValueType::Text, &j!(3)).unwrap(),
        Value::Text("3".into())
    );
    assert_eq!(
        json_to_value(ValueType::DateTime, &j!("soon")).unwrap(),
        Value::Text("soon".into())
    );
    assert!(json_to_value(ValueType::Enum, &j!(-1)).is_err());
    assert!(json_to_value(ValueType::Enum, &j!(5_000_000_000u64)).is_err());
    assert_eq!(value_to_json(&Value::Number(3.0)).unwrap(), j!(3));
    assert_eq!(value_to_json(&Value::Number(1e20)).unwrap(), j!(1e20));
    assert_eq!(value_to_json(&Value::Number(0.5)).unwrap(), j!(0.5));
    assert!(json_to_value(ValueType::Boolean, &j!(1)).is_err());
    assert_eq!(
        StoreError::Mentat("m".into()).to_string(),
        "mentat error: m"
    );
}

/// The `bound_model` fact table's rows, sorted by dimensions.
type FactRow = (String, String, Option<f64>, Option<i32>);
fn fact_rows(table: &str) -> Vec<FactRow> {
    client()
        .query(&format!("SELECT * FROM {table} ORDER BY 1, 2"), &[])
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
        .collect()
}

fn row(q: &str, p: &str, pr: Option<f64>, qt: Option<i32>) -> FactRow {
    (q.to_string(), p.to_string(), pr, qt)
}

/// Row versions: an unchanged xmin means the row was not written.
fn xmins(sql: &str) -> Vec<String> {
    client()
        .query(sql, &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// The coordinate of the `bound_model` cell at quarter `q`, product `p`.
fn at(m: &Model, q: &str, p: &str) -> Coordinate {
    let id = |c: CategoryId, n: &str| {
        m.items
            .values()
            .find(|i| i.category == c && i.name.0 == n)
            .unwrap()
            .id
    };
    Coordinate::from_pairs([(T, id(T, q)), (P, id(P, p))])
}

const PRICE: MeasureId = MeasureId(100);
const QTY: MeasureId = MeasureId(101);

/// G4: an aggregated binding loads one aggregated cell per coordinate, and
/// a save that edits one is refused.
#[test]
fn aggregated_bindings_load_folded_and_are_read_only() {
    let Some(url) = live("g4_agg") else { return };
    let table = format!("g4_agg_{}", std::process::id());
    client()
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; \
             CREATE TABLE {table} (quarter text, product text, price float8); \
             INSERT INTO {table} VALUES ('Q1','Widget',10), ('Q1','Widget',30), ('Q2','Widget',5), \
               ('Q1','Widget',10), ('Q1','Widget',NULL), ('Q3','Widget',NULL)"
        ))
        .unwrap();
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = Model::new();
    m.add_category(T, "Time");
    m.add_category(P, "Product");
    m.add_measure(measure(100, "Price", &[T, P], MeasureKind::Input));
    m.add_measure(measure(101, "Prices", &[T, P], MeasureKind::Input));
    s.save_model(&m).unwrap();
    for (id, agg) in [(100, "sum"), (101, "count_distinct")] {
        s.client
            .execute(
                "INSERT INTO improv.binding(model_id, measure_id, rel, value_col, dim_cols, agg) \
                 VALUES ($1, $2, $3::text::regclass, 'price', \
                         '{\"Time\":\"quarter\",\"Product\":\"product\"}', $4)",
                &[&s.model_id, &i64::from(id), &table, &agg],
            )
            .unwrap();
    }
    let mut m = s.load_model().unwrap();
    let cell = |m: &Model, q| m.inputs.get(&(PRICE, at(m, q, "Widget"))).cloned();
    assert_eq!(cell(&m, "Q1"), Some(Value::Number(50.0)));
    assert_eq!(cell(&m, "Q2"), Some(Value::Number(5.0)));
    // count_distinct as count(DISTINCT): NULLs not counted, all-NULL is 0.
    let n = |m: &Model, q| m.inputs.get(&(QTY, at(m, q, "Widget"))).cloned();
    assert_eq!(n(&m, "Q1"), Some(Value::Number(2.0)));
    assert_eq!(n(&m, "Q3"), Some(Value::Number(0.0)));
    s.save_model(&m).unwrap();
    m.set_input(PRICE, at(&m, "Q1", "Widget"), Value::Number(1.0));
    let e = s.save_model(&m).unwrap_err();
    assert!(
        matches!(&e, StoreError::Integrity(msg) if msg == "aggregated measure Price is read-only"),
        "{e}"
    );
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// G5: bool, text and date/timestamp columns load as their value types and a
/// GUI edit of a bool cell writes the bool column.
#[test]
fn typed_bound_columns_load_and_save() {
    let Some(url) = live("g5_types") else { return };
    // A client east of Greenwich: a date is still that date.
    let set = "-c TimeZone=Europe/Berlin -c DateStyle=German";
    let url = match url.split_once("?model=") {
        Some((dsn, m)) if !dsn.contains("://") => format!("{dsn} options='{set}'?model={m}"),
        _ => format!(
            "{url}&options={}",
            set.replace(' ', "%20").replace('=', "%3D")
        ),
    };
    let table = format!("g5_types_{}", std::process::id());
    client()
        .batch_execute(&format!(
            "DROP TABLE IF EXISTS {table}; \
             CREATE TABLE {table} (product text PRIMARY KEY, active bool, category varchar(20), \
                                   launched date, seen timestamptz); \
             INSERT INTO {table} VALUES ('Widget', true, 'tools', '2026-01-02', \
                                         '2026-03-04 05:06:07+00')"
        ))
        .unwrap();
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = Model::new();
    m.add_category(P, "Product");
    let typed = [
        (100, "Active", ValueType::Boolean, "active"),
        (101, "Category", ValueType::Text, "category"),
        (102, "Launched", ValueType::DateTime, "launched"),
        (103, "Seen", ValueType::DateTime, "seen"),
    ];
    for (id, name, vt, _) in typed {
        let mut me = measure(id, name, &[P], MeasureKind::Input);
        me.value_type = vt;
        m.add_measure(me);
    }
    s.save_model(&m).unwrap();
    for (id, _, _, col) in typed {
        s.client
            .execute(
                "INSERT INTO improv.binding(model_id, measure_id, rel, value_col, dim_cols) \
                 VALUES ($1, $2, $3::text::regclass, $4, '{\"Product\":\"product\"}')",
                &[&s.model_id, &i64::from(id), &table, &col],
            )
            .unwrap();
    }
    let mut m = s.load_model().unwrap();
    let w = Coordinate::from_pairs([(
        P,
        m.items.values().find(|i| i.name.0 == "Widget").unwrap().id,
    )]);
    let get = |m: &Model, id| m.inputs[&(MeasureId(id), w.clone())].clone();
    for (id, _, vt, _) in typed {
        assert_eq!(m.measures[&MeasureId(id)].value_type, vt);
    }
    assert_eq!(get(&m, 100), Value::Boolean(true));
    assert_eq!(get(&m, 101), Value::Text("tools".into()));
    let ts = |s: &str| {
        Value::DateTime(
            chrono::DateTime::parse_from_rfc3339(s)
                .unwrap()
                .with_timezone(&chrono::Utc),
        )
    };
    assert_eq!(get(&m, 102), ts("2026-01-02T00:00:00Z"));
    assert_eq!(get(&m, 103), ts("2026-03-04T05:06:07Z"));

    m.set_input(MeasureId(100), w.clone(), Value::Boolean(false));
    m.set_input(MeasureId(102), w.clone(), ts("2026-06-01T00:00:00Z"));
    m.set_input(MeasureId(103), w.clone(), ts("2027-01-01T00:00:00Z"));
    s.save_model(&m).unwrap();
    let r = client()
        .query_one(
            &format!("SELECT active, category, launched::text, seen = '2027-01-01Z' FROM {table}"),
            &[],
        )
        .unwrap();
    assert!(!r.get::<_, bool>(0));
    assert_eq!(r.get::<_, String>(1), "tools");
    assert_eq!(r.get::<_, String>(2), "2026-06-01");
    assert!(r.get::<_, bool>(3));
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// A listener that has to look sees every change to what a bound measure
/// reads as, in a partitioned table, through a view or a foreign table and
/// under an aggregate, and nothing else: not a rolled back write, nor one of
/// a column no measure is bound to. It says each once.
#[test]
fn changed_rows_of_a_bound_table_are_seen() {
    let Some(url) = live("watch") else { return };
    let table = format!("watch_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let (conn, _) = split_model_url(&url).unwrap();
    let mut l = Listener::connect(&conn, s.model_id, true).unwrap();
    // Whether a look finds other rows than the last one.
    let moved = |l: &mut Listener| {
        let was = l.watch.as_ref().unwrap().data;
        let heard = l.look(true).unwrap();
        heard.iter().any(|h| h.data != was)
    };
    assert!(moved(&mut l), "the first look: the caller loaded before it");
    let mut c = client();
    let mut run = |sql: &str| c.batch_execute(&sql.replace("$t", &table)).unwrap();
    // The table as a partitioned one, and a view and a foreign table over it.
    run("DROP TABLE $t;
         CREATE TABLE $t (quarter text, product text, price numeric, qty int, note text)
           PARTITION BY LIST (quarter);
         CREATE TABLE $t_q1 PARTITION OF $t FOR VALUES IN ('Q1');
         CREATE TABLE $t_rest PARTITION OF $t DEFAULT;
         INSERT INTO $t VALUES ('Q1', 'Widget', 1, 10), ('Q2', 'Widget', 2, 20),
           ('Q2', 'Gadget', 3, NULL);
         CREATE VIEW $t_view AS SELECT * FROM $t");
    // Not every server lets this one in over its own socket.
    let far = "CREATE EXTENSION IF NOT EXISTS postgres_fdw;
         DO $$ BEGIN
           EXECUTE format('CREATE SERVER $t_far FOREIGN DATA WRAPPER postgres_fdw
             OPTIONS (dbname %L, port %L)', current_database(), current_setting('port'));
           EXECUTE format('CREATE USER MAPPING FOR CURRENT_USER SERVER $t_far
             OPTIONS (user %L)', current_user);
         END $$;
         CREATE FOREIGN TABLE $t_remote (quarter text, product text, price numeric, qty int)
           SERVER $t_far OPTIONS (table_name '$t');
         SELECT * FROM $t_remote";
    let far = client().batch_execute(&far.replace("$t", &table));
    if let Err(e) = &far {
        println!("skipped the foreign table: {e:?}");
    }
    let agg = "UPDATE improv.binding SET rel = $2::text::regclass, \
               agg = CASE WHEN $3 THEN 'sum' END WHERE model_id = $1";
    for (rel, sum) in [
        ("", false),
        ("", true),
        ("_view", false),
        ("_remote", false),
    ] {
        if rel == "_remote" && far.is_err() {
            continue;
        }
        let of = format!("{table}{rel}, agg {sum}");
        let rel = format!("{table}{rel}");
        (s.client.execute(agg, &[&s.model_id, &rel, &sum])).unwrap();
        assert!(moved(&mut l), "{of}: another binding");
        for sql in [
            "SELECT 1",
            "UPDATE $t SET note = 'x'",
            "BEGIN; UPDATE $t SET price = 9; ROLLBACK",
        ] {
            run(sql);
            assert!(!moved(&mut l), "{of}: {sql}");
        }
        for sql in [
            "UPDATE $t SET price = price + 1 WHERE quarter = 'Q1'",
            "UPDATE $t SET qty = 5 WHERE product = 'Gadget'",
            "UPDATE $t SET price = 5 - price WHERE quarter = 'Q2'",
            "UPDATE $t SET product = 'Gizmo' WHERE quarter = 'Q1'",
            "INSERT INTO $t VALUES ('Q3', 'Widget', 1, 1)",
            "DELETE FROM $t WHERE quarter = 'Q3'",
            "TRUNCATE $t_q1",
            "INSERT INTO $t VALUES ('Q1', 'Widget', 1, 10)",
        ] {
            run(sql);
            assert!(moved(&mut l), "{of}: {sql}");
            assert!(!moved(&mut l), "{of}: {sql}, once");
        }
        run("UPDATE $t SET qty = NULL WHERE product = 'Gadget'");
    }

    // Locked against reading: not known, and soon said.
    (s.client.execute(agg, &[&s.model_id, &table, &false])).unwrap();
    assert!(moved(&mut l));
    let mut locker = client();
    let mut lock = locker.transaction().unwrap();
    (lock.batch_execute(&format!(
        "LOCK TABLE {table}; UPDATE {table} SET price = 50"
    )))
    .unwrap();
    let asked = Instant::now();
    assert!(!moved(&mut l), "locked");
    assert!(asked.elapsed() < Duration::from_secs(2));
    lock.commit().unwrap();
    assert!(moved(&mut l), "unlocked");
    // What cannot be read is a change, and so is what can be again.
    run("DROP SERVER IF EXISTS $t_far CASCADE; DROP VIEW $t_view; \
         ALTER TABLE $t RENAME price TO cost");
    assert!(moved(&mut l) && !moved(&mut l), "a column dropped");
    assert!(s.load_model().is_err());
    l.watch.as_mut().unwrap().data -= UNKNOWN_MS;
    assert!(moved(&mut l) && !moved(&mut l), "again after a minute");
    run("ALTER TABLE $t RENAME cost TO price");
    assert!(moved(&mut l) && !moved(&mut l), "and back");
    // A column of any name is only a column.
    run("ALTER TABLE $t RENAME product TO r");
    let dims = "UPDATE improv.binding SET dim_cols = '{\"Time\":\"quarter\",\"Product\":\"r\"}' \
                WHERE model_id = $1";
    s.client.execute(dims, &[&s.model_id]).unwrap();
    assert!(moved(&mut l));
    run("UPDATE $t SET price = price + 1");
    assert!(moved(&mut l), "a column named r");
    run("DROP TABLE $t");
}

/// What [`PgModelStore::listen`] gives on a plain catalog: nothing for a
/// model with no bound measure, else a listener that looks. It says at once
/// that the rows moved, rests between its looks, and tells of a save by the
/// version alone.
#[test]
fn a_plain_catalog_is_looked_at() {
    let Some(url) = live("looks") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    if s.listen(&url).unwrap().is_some() {
        println!("skipped: this database notifies");
        return;
    }
    s.tx_high_water().unwrap();
    assert!(!s.has_bindings());
    let table = format!("looks_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let tx = s.tx_high_water().unwrap();
    assert!(s.has_bindings());
    let (conn, _) = split_model_url(&url).unwrap();
    let mut l = Listener::connect(&conn, s.model_id, true).unwrap();
    let soon = Duration::from_millis(50);
    let first = l.wait(soon).unwrap();
    assert_eq!(first.iter().map(|h| h.tx).collect::<Vec<_>>(), [tx]);
    client()
        .execute(&format!("UPDATE {table} SET price = 99"), &[])
        .unwrap();
    assert!(
        l.looks_at().unwrap() > Instant::now() + soon * 4,
        "it rests"
    );
    assert_eq!(l.wait(soon).unwrap(), [], "no look yet");
    // Another client saves: the version moves, the rows are not looked at.
    let m = s.load_model().unwrap();
    s.save_model(&m).unwrap();
    let data = first[0].data;
    assert_eq!(l.wait(soon).unwrap(), [Heard { tx: tx + 1, data }]);
    let rows = l.wait(Duration::from_secs(5)).unwrap();
    assert!(rows.len() == 1 && rows[0].data > data, "{rows:?}");
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// G2 (a): a SQL edit to a bound row survives a save that changed another
/// cell, here through a second handle carrying the loading one's snapshot.
#[test]
fn a_save_keeps_sql_edits_to_cells_it_did_not_change() {
    let Some(url) = live("g2_keep") else { return };
    let table = format!("g2_keep_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    client()
        .execute(
            &format!("UPDATE {table} SET price = 99 WHERE quarter = 'Q2'"),
            &[],
        )
        .unwrap();
    m.set_input(PRICE, at(&m, "Q1", "Widget"), Value::Number(12.5));
    let mut h = PgModelStore::open(&url).unwrap();
    h.set_loaded_tx(s.loaded_tx());
    h.set_snapshot(s.snapshot().cloned());
    h.save_model(&m).unwrap();
    assert_eq!(
        fact_rows(&table),
        [
            row("Q1", "Gadget", Some(20.0), None),
            row("Q1", "Widget", Some(12.5), Some(100)),
            row("Q2", "Widget", Some(99.0), Some(110)),
        ]
    );
    // The snapshot is now the saved state: the next save is diffed from it.
    m.set_input(PRICE, at(&m, "Q1", "Widget"), Value::Number(13.0));
    h.save_model(&m).unwrap();
    assert_eq!(fact_rows(&table)[1].2, Some(13.0));
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// G2 (b): editing a cell SQL changed since the load is a conflict, and the
/// whole save rolls back. The same for removing such a cell, and for adding
/// a cell whose row SQL has since filled.
#[test]
fn editing_a_cell_changed_in_sql_conflicts() {
    let Some(url) = live("g2_conflict") else {
        return;
    };
    let table = format!("g2_conflict_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let loaded = s.load_model().unwrap();
    let tx = s.loaded_tx();
    let snap = s.snapshot().cloned();
    let retry = |s: &mut PgModelStore, m: &Model| {
        s.set_loaded_tx(tx);
        s.set_snapshot(snap.clone());
        let e = s.save_model(m).unwrap_err();
        assert!(matches!(e, StoreError::Conflict(_)), "{e}");
        e.to_string()
    };
    client()
        .execute(
            &format!("UPDATE {table} SET qty = 5 WHERE quarter = 'Q1' AND product = 'Widget'"),
            &[],
        )
        .unwrap();
    let before = fact_rows(&table);

    // Price (written first) changes too: it must roll back with the rest.
    let mut m = loaded.clone();
    m.set_input(PRICE, at(&m, "Q2", "Widget"), Value::Number(1.0));
    m.set_input(QTY, at(&m, "Q1", "Widget"), Value::Number(7.0));
    let e = retry(&mut s, &m);
    assert!(
        e.contains("bound cell Quantity[Widget, Q1] was changed in the database"),
        "{e}"
    );
    assert!(e.contains("reload and retry"), "{e}");
    assert_eq!(fact_rows(&table), before);
    assert_eq!(s.tx_high_water().unwrap(), tx.unwrap());

    // Removing the SQL-changed cell conflicts as well.
    let mut m = loaded.clone();
    m.inputs.remove(&(QTY, at(&m, "Q1", "Widget")));
    retry(&mut s, &m);
    assert_eq!(fact_rows(&table), before);

    // An added cell whose row now holds a value: conflict; the INSERT of
    // another added cell in the same save rolls back.
    client()
        .execute(
            &format!("UPDATE {table} SET qty = 3 WHERE product = 'Gadget'"),
            &[],
        )
        .unwrap();
    let before = fact_rows(&table);
    let mut m = loaded.clone();
    m.set_input(QTY, at(&m, "Q1", "Gadget"), Value::Number(8.0));
    m.add_item(ItemId(500), T, "Q9");
    m.set_input(QTY, at(&m, "Q9", "Widget"), Value::Number(1.0));
    let e = retry(&mut s, &m);
    assert!(e.contains("Quantity[Gadget, Q1]"), "{e}");
    assert_eq!(fact_rows(&table), before);

    // After a reload the same edit goes through.
    let mut m = s.reload_model().unwrap();
    m.set_input(QTY, at(&m, "Q1", "Widget"), Value::Number(7.0));
    s.save_model(&m).unwrap();
    assert_eq!(fact_rows(&table)[1].3, Some(7));
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// G2 (c): a removed bound cell NULLs its value column and keeps the row,
/// even when its item was deleted too.
#[test]
fn a_removed_bound_cell_nulls_only_its_column() {
    let Some(url) = live("g2_remove") else { return };
    let table = format!("g2_remove_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    m.inputs.remove(&(PRICE, at(&m, "Q1", "Widget")));
    // Delete item Q2 with its cells.
    let q2 = at(&m, "Q2", "Widget").get(T).unwrap();
    m.inputs.retain(|(_, c), _| c.get(T) != Some(q2));
    m.items.remove(&q2);
    s.save_model(&m).unwrap();
    assert_eq!(
        fact_rows(&table),
        [
            row("Q1", "Gadget", Some(20.0), None),
            row("Q1", "Widget", None, Some(100)),
            row("Q2", "Widget", None, None),
        ]
    );
    assert_eq!(s.load_model().unwrap().inputs, m.inputs);
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// G2 (d): an unchanged save writes no fact-table or `improv.cell` row.
#[test]
fn an_unchanged_save_writes_no_cells() {
    let Some(url) = live("g2_noop") else { return };
    let table = format!("g2_noop_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    m.add_measure(measure(103, "Note", &[P], MeasureKind::Input));
    let w = Coordinate::from_pairs([(P, ItemId(20))]);
    m.set_input(MeasureId(103), w, Value::Number(1.0));
    s.save_model(&m).unwrap();
    let fact = format!("SELECT xmin::text FROM {table} ORDER BY quarter, product");
    let cell = format!(
        "SELECT xmin::text FROM improv.cell WHERE model_id = {} ORDER BY coord",
        s.model_id
    );
    let (f0, c0) = (xmins(&fact), xmins(&cell));
    assert_eq!((f0.len(), c0.len()), (3, 1));
    let fresh = s.load_model().unwrap();
    s.save_model(&fresh).unwrap();
    s.save_model(&m).unwrap();
    assert_eq!((xmins(&fact), xmins(&cell)), (f0, c0));
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// G2 (e): rows another client added after the load survive a save (the
/// saver deletes only rows it loaded), and so does its unbound cell, while
/// what the saver itself dropped is deleted. Dropping a bound measure
/// leaves its column alone.
#[test]
fn rows_added_by_another_client_survive_a_save() {
    let Some(url) = live("g2_others") else { return };
    let table = format!("g2_others_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    m.add_measure(measure(103, "Note", &[P], MeasureKind::Input));
    let (w, g) = (
        Coordinate::from_pairs([(P, ItemId(20))]),
        Coordinate::from_pairs([(P, ItemId(21))]),
    );
    m.set_input(MeasureId(103), w.clone(), Value::Number(1.0));
    m.set_input(MeasureId(103), g.clone(), Value::Number(2.0));
    let mut v = sample().views[&ViewId(1)].clone();
    v.measure = PRICE;
    m.add_view(v);
    s.save_model(&m).unwrap();
    let mid = s.model_id;
    client()
        .batch_execute(&format!(
            "INSERT INTO improv.category VALUES ({mid}, 9, 'Region'); \
             INSERT INTO improv.item VALUES ({mid}, 900, 9, 'East'); \
             INSERT INTO improv.measure(model_id, id, name, value_type, kind) \
                 VALUES ({mid}, 900, 'Extra', 'number', 'input'); \
             INSERT INTO improv.view VALUES ({mid}, 9, 'Theirs', \
                 (SELECT layout FROM improv.view WHERE model_id = {mid} AND id = 1)); \
             INSERT INTO improv.cell VALUES ({mid}, 900, '{{}}', '5')"
        ))
        .unwrap();
    m.inputs.remove(&(MeasureId(103), g));
    m.set_input(MeasureId(103), w, Value::Number(3.0));
    m.measures.remove(&MeasureId(102));
    m.views.clear();
    s.save_model(&m).unwrap();
    let ids = |t: &str| -> Vec<i64> {
        client()
            .query(
                &format!("SELECT id FROM improv.{t} WHERE model_id = $1 ORDER BY id"),
                &[&mid],
            )
            .unwrap()
            .iter()
            .map(|r| r.get(0))
            .collect()
    };
    assert_eq!(ids("category"), [1, 2, 9]);
    assert!(ids("item").contains(&900));
    assert_eq!(ids("measure"), [100, 101, 103, 900]);
    assert_eq!(ids("view"), [9]);
    let cells: Vec<(i64, String)> = client()
        .query(
            "SELECT measure_id, value::text FROM improv.cell WHERE model_id = $1 ORDER BY 1",
            &[&mid],
        )
        .unwrap()
        .iter()
        .map(|r| (r.get(0), r.get(1)))
        .collect();
    assert_eq!(cells, [(103, "3".to_string()), (900, "5".to_string())]);

    // Deleting a bound measure (and so its cells) keeps its column's values.
    let before = fact_rows(&table);
    m.inputs.retain(|(id, _), _| *id != QTY);
    m.measures.remove(&QTY);
    let orphan = client()
        .query_one(
            "SELECT rel::oid, value_col, dim_cols::text FROM improv.binding \
             WHERE model_id = $1 AND measure_id = 101",
            &[&mid],
        )
        .unwrap();
    s.save_model(&m).unwrap();
    assert_eq!(fact_rows(&table), before);
    let bindings = |c: &mut Client| -> i64 {
        c.query_one(
            "SELECT count(*) FROM improv.binding WHERE model_id = $1",
            &[&mid],
        )
        .unwrap()
        .get(0)
    };
    assert_eq!(bindings(&mut client()), 1, "its binding went with it");
    let reload = || PgModelStore::open(&url).unwrap().load_model();
    let back = reload().expect("the model still opens");
    assert_eq!(back.measures.keys().filter(|k| **k == QTY).count(), 0);

    // The row a save before 0.15.1 left behind: the model opens past it,
    // and the next structural save removes it.
    let (rel, col, dims): (u32, String, String) = (orphan.get(0), orphan.get(1), orphan.get(2));
    client()
        .execute(
            "INSERT INTO improv.binding(model_id, measure_id, rel, value_col, dim_cols) \
             VALUES ($1, 101, $2::oid::regclass, $3, $4::text::jsonb)",
            &[&mid, &rel, &col, &dims],
        )
        .unwrap();
    assert_eq!(reload().expect("opens past the orphan"), back);
    s.load_model().unwrap();
    s.save_changes(&back, &[], true).unwrap();
    assert_eq!(bindings(&mut client()), 1);
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// Renaming an item that a bound table names is refused, as renaming its
/// category is: the next load would read the table's name as another item
/// holding every cell. An item no table names can be renamed.
#[test]
fn an_item_of_a_bound_table_is_renamed_in_the_table() {
    let Some(url) = live("rename_item") else {
        return;
    };
    let table = format!("rename_item_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let m = s.load_model().unwrap();
    let mut renamed = m.clone();
    renamed.items.get_mut(&ItemId(20)).unwrap().name = Name("Gizmo".into());
    let e = s.save_model(&renamed).unwrap_err().to_string();
    assert!(
        e.contains("cannot rename item \"Widget\" to \"Gizmo\"") && e.contains("product"),
        "{e}"
    );
    assert_eq!(s.load_model().unwrap(), m, "nothing was written");

    // An item no row names is the model's own, and so is one of a category
    // the table has no column for, even with a name the table holds.
    let mut m = m;
    m.add_item(ItemId(500), P, "Loose");
    m.add_category(CategoryId(9), "Scenario");
    m.add_item(ItemId(501), CategoryId(9), "Widget");
    s.save_model(&m).unwrap();
    m.items.get_mut(&ItemId(500)).unwrap().name = Name("Spare".into());
    m.items.get_mut(&ItemId(501)).unwrap().name = Name("Base".into());
    s.save_model(&m).unwrap();
    assert_eq!(s.load_model().unwrap(), m);
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// A load mints items for a bound table's new values without moving the
/// model's version. An item this client added under such an id, or name,
/// is a conflict: it must not take over the other's row.
#[test]
fn a_new_item_never_takes_over_an_id_another_client_minted() {
    let Some(url) = live("mint_clash") else {
        return;
    };
    let table = format!("mint_clash_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let m = s.load_model().unwrap();
    client()
        .batch_execute(&format!("INSERT INTO {table} VALUES ('Q1', 'East', 7, 7)"))
        .unwrap();
    let theirs = PgModelStore::open(&url).unwrap().load_model().unwrap();
    let east = theirs.items.values().find(|i| i.name.0 == "East").unwrap();
    for (id, name) in [(east.id, "West"), (ItemId(900), "East")] {
        let mut mine = m.clone();
        mine.add_item(id, P, name);
        let e = s.save_model(&mine).unwrap_err();
        assert!(matches!(e, StoreError::Conflict(_)), "{id:?} {name}: {e}");
    }
    assert_eq!(s.load_model().unwrap(), theirs, "East is still East");
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// One save can give a deleted item's name to a new item, and swap two
/// names, although `item_name_uniq` allows a name once per category.
#[test]
fn item_names_can_be_freed_and_swapped_in_one_save() {
    let Some(url) = live("item_names") else {
        return;
    };
    let mut s = PgModelStore::open(&url).unwrap();
    let mut m = sample();
    s.save_model(&m).unwrap();
    s.load_model().unwrap();
    m.items.remove(&ItemId(13));
    m.categories.get_mut(&T).unwrap().items.pop();
    m.inputs.retain(|(_, at), _| at.get(T) != Some(ItemId(13)));
    m.add_item(ItemId(40), T, "Q4");
    m.items.get_mut(&ItemId(20)).unwrap().name = Name("Gadget".into());
    m.items.get_mut(&ItemId(21)).unwrap().name = Name("Widget".into());
    s.save_model(&m).unwrap();
    assert_eq!(s.load_model().unwrap(), m);

    // Two items of one name are this model's own mistake, not a conflict.
    m.add_item(ItemId(41), T, "Q1");
    let e = s.save_model(&m).unwrap_err();
    assert!(e.to_string().contains("item_name_uniq"), "{e}");
}

/// Without a snapshot a save writes every bound cell, unchecked (the
/// pre-G2 behaviour); a guard matching several rows is a conflict.
#[test]
fn snapshotless_saves_overwrite_and_duplicate_rows_conflict() {
    let Some(url) = live("g2_blind") else { return };
    let table = format!("g2_blind_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    client()
        .execute(
            &format!("UPDATE {table} SET price = 99 WHERE quarter = 'Q2'"),
            &[],
        )
        .unwrap();
    m.add_item(ItemId(500), T, "Q9");
    m.set_input(PRICE, at(&m, "Q9", "Widget"), Value::Number(1.0));
    s.set_snapshot(None);
    s.save_model(&m).unwrap();
    assert_eq!(
        fact_rows(&table),
        [
            row("Q1", "Gadget", Some(20.0), None),
            row("Q1", "Widget", Some(10.0), Some(100)),
            row("Q2", "Widget", Some(11.0), Some(110)),
            row("Q9", "Widget", Some(1.0), None),
        ]
    );
    // The save took a snapshot; a duplicate row then makes the guard match
    // two rows.
    client()
        .batch_execute(&format!(
            "ALTER TABLE {table} DROP CONSTRAINT {table}_pkey; \
             INSERT INTO {table} VALUES ('Q9', 'Widget', 1, NULL)"
        ))
        .unwrap();
    m.set_input(PRICE, at(&m, "Q9", "Widget"), Value::Number(2.0));
    let e = s.save_model(&m).unwrap_err();
    assert!(e.to_string().contains("Price[Widget, Q9]"), "{e}");
    client()
        .batch_execute(&format!("DROP TABLE {table}"))
        .unwrap();
}

/// A binding's aggregate in SQL: `bool` min/max are `bool_and`/`bool_or`
/// (Postgres has no `max(bool)`), the rest by name, `count_distinct` as
/// `count(…)` (over rows the load made distinct); anything else is refused.
#[test]
fn agg_call_spells_each_aggregate() {
    use super::agg_call;
    assert_eq!(
        agg_call("max", "v", ValueType::Boolean).unwrap(),
        "bool_or(v)"
    );
    assert_eq!(
        agg_call("min", "v", ValueType::Boolean).unwrap(),
        "bool_and(v)"
    );
    assert_eq!(agg_call("max", "v", ValueType::Number).unwrap(), "max(v)");
    assert_eq!(agg_call("sum", "v", ValueType::Number).unwrap(), "sum(v)");
    assert_eq!(
        agg_call("count_distinct", "v", ValueType::Text).unwrap(),
        "count(v)"
    );
    assert!(agg_call("median", "v", ValueType::Number).is_err());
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

/// Random cell edits (set, change, clear) on `m`'s unbound measure 100
/// (Time x Product) and, in a bound model, the fact table's Qty: the
/// changed cells.
fn random_edits(m: &mut Model, rng: &mut Rng, measures: &[u32]) -> Vec<(MeasureId, Coordinate)> {
    let cats: Vec<CategoryId> = {
        let mut c: Vec<_> = m.categories.keys().copied().collect();
        c.sort();
        c
    };
    let measures: Vec<u32> = measures
        .iter()
        .copied()
        .filter(|i| m.measures.contains_key(&MeasureId(*i)))
        .collect();
    let mut out = Vec::new();
    for _ in 0..1 + rng.below(4) {
        let mid = MeasureId(measures[rng.below(measures.len() as u64) as usize]);
        let mcats = m.measures[&mid].categories.clone();
        let mut pairs = Vec::new();
        for c in mcats.iter().filter(|c| cats.contains(c)) {
            let items = &m.categories[c].items;
            pairs.push((*c, items[rng.below(items.len() as u64) as usize]));
        }
        let at = Coordinate::from_pairs(pairs);
        if rng.below(4) == 0 {
            m.inputs.remove(&(mid, at.clone()));
        } else {
            m.set_input(mid, at.clone(), Value::Number(rng.below(5) as f64));
        }
        out.push((mid, at));
    }
    out
}

/// Random edits saved through `save_cells` leave the database as
/// `save_model` of the same edits does: both reload to the model.
#[test]
fn save_cells_matches_save_model_after_random_edits() {
    let (Some(ua), Some(ub)) = (live("cells_a"), live("cells_b")) else {
        return;
    };
    let mut m = sample();
    let mut a = PgModelStore::open(&ua).unwrap();
    let mut b = PgModelStore::open(&ub).unwrap();
    a.save_model(&m).unwrap();
    b.save_model(&m).unwrap();
    let inputs: Vec<u32> = {
        let mut v: Vec<u32> = m
            .measures
            .values()
            .filter(|x| !x.is_derived() && x.value_type == ValueType::Number)
            .filter(|x| !m.external_calls.contains_key(&x.id))
            .map(|x| x.id.0)
            .collect();
        v.sort();
        v
    };
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let quantity = m.measures[&MeasureId(101)].clone();
    for round in 0..40u32 {
        let structure = round % 4 == 3;
        if structure {
            match rng.below(4) {
                0 => m.add_item(ItemId(500 + round), P, format!("p{round}")),
                1 => m.categories.get_mut(&T).unwrap().name = Name(format!("Time{round}")),
                2 => m.add_view(
                    serde_json::from_value(serde_json::json!({
                        "id": 900 + round, "name": format!("v{round}"), "measure": 100
                    }))
                    .unwrap(),
                ),
                _ if m.measures.contains_key(&MeasureId(101)) => {
                    m.measures.remove(&MeasureId(101));
                    m.inputs.retain(|k, _| k.0 != MeasureId(101));
                }
                _ => m.add_measure(quantity.clone()),
            }
        }
        let changed = random_edits(&mut m, &mut rng, &inputs);
        if structure {
            a.save_changes(&m, &changed, true).unwrap();
        } else {
            a.save_cells(&m, &changed).unwrap();
        }
        b.save_model(&m).unwrap();
        if round % 10 == 9 {
            let la = PgModelStore::open(&ua).unwrap().load_model().unwrap();
            let lb = PgModelStore::open(&ub).unwrap().load_model().unwrap();
            assert_eq!(la, lb, "round {round}");
            assert_eq!(la.inputs, m.inputs, "round {round}");
            // The handle's snapshot followed the cells it wrote.
            assert_eq!(a.snapshot().unwrap().cells, m.inputs);
        }
    }
    a.save_model(&m).unwrap();
    assert_eq!(PgModelStore::open(&ua).unwrap().load_model().unwrap(), m);
}

/// Bound cells: written to the fact table under the per-cell guard, a
/// cleared one nulls its column, and a stale handle is refused.
#[test]
fn save_cells_writes_bound_cells_and_refuses_stale_handles() {
    let Some(url) = live("cells_bound") else {
        return;
    };
    let table = format!("public.fact_cells_{}", std::process::id());
    let mut s = bound_model(&url, &table);
    let mut m = s.load_model().unwrap();
    let mut other = PgModelStore::open(&url).unwrap();
    other.load_model().unwrap();
    let mut rng = Rng(7);
    for _ in 0..10 {
        let changed = random_edits(&mut m, &mut rng, &[100, 101]);
        s.save_cells(&m, &changed).unwrap();
    }
    let back = PgModelStore::open(&url).unwrap().load_model().unwrap();
    assert_eq!(back.inputs, m.inputs);

    // `other` loaded before those saves: refused, nothing written.
    let mut mo = m.clone();
    let k = mo.inputs.keys().next().unwrap().clone();
    mo.set_input(k.0, k.1.clone(), Value::Number(99.0));
    let e = other.save_cells(&mo, std::slice::from_ref(&k)).unwrap_err();
    assert!(matches!(e, StoreError::Conflict(_)), "{e}");
    assert_eq!(
        PgModelStore::open(&url)
            .unwrap()
            .load_model()
            .unwrap()
            .inputs,
        m.inputs
    );

    // A cell of a measure never saved writes nothing.
    let mut m2 = m.clone();
    m2.add_measure(measure(4242, "Unsaved", &[], MeasureKind::Input));
    m2.set_input(MeasureId(4242), Coordinate::new(), Value::Number(1.0));
    let e = s
        .save_cells(&m2, &[(MeasureId(4242), Coordinate::new())])
        .unwrap_err();
    assert!(matches!(e, StoreError::Integrity(_)), "{e}");

    // Without a snapshot the cells are written unchecked.
    let mut fresh = PgModelStore::open(&url).unwrap();
    m.set_input(k.0, k.1.clone(), Value::Number(5.0));
    fresh.save_cells(&m, std::slice::from_ref(&k)).unwrap();
    m.inputs.remove(&k);
    fresh.save_cells(&m, std::slice::from_ref(&k)).unwrap();
    let back = PgModelStore::open(&url).unwrap().load_model().unwrap();
    assert_eq!(back.inputs, m.inputs);
    assert!(fresh.take_snapshot().is_none());
    client()
        .batch_execute(&format!("DROP TABLE IF EXISTS {table}"))
        .unwrap();
}

/// A plain catalog (no pg_improv 0.13+) has no policies and cannot keep
/// any: load reads none, the version is 0, and a save says what is needed.
/// The extension's side is `crates/pg_improv/tests/policies.sh`.
#[test]
fn a_plain_catalog_keeps_no_policies() {
    let Some(url) = live("policies") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    if s.has_policies().unwrap() {
        println!("skipped: this database has pg_improv's policy functions");
        return;
    }
    assert_eq!(s.load_policies().unwrap(), None);
    assert_eq!(s.policy_version().unwrap(), 0);
    let e = s
        .save_policies(Some(("permit (principal, action, resource);", "")))
        .unwrap_err()
        .to_string();
    assert!(e.contains("pg_improv 0.13 or later"), "{e}");
    assert!(s.save_policies(None).is_err());
}

/// Under pg_improv 0.13+ (`IMPROV_TEST_PG_EXT`, a `postgres://` URL of a
/// database with the extension, connecting as a superuser): set, load, version and clear go
/// through `improv.set_policies` and `improv.policies`, which validate
/// and audit.
#[test]
fn pg_improv_keeps_the_policies() {
    let Ok(dsn) = std::env::var("IMPROV_TEST_PG_EXT") else {
        println!("skipped: IMPROV_TEST_PG_EXT not set");
        return;
    };
    let name = format!("t_policies_{}", std::process::id());
    let sep = if dsn.contains('?') { '&' } else { '?' };
    let mut s = PgModelStore::open(&format!("{dsn}{sep}model={name}")).unwrap();
    assert!(s.has_policies().unwrap());
    assert_eq!(s.load_policies().unwrap(), None);
    assert_eq!(s.policy_version().unwrap(), 0);
    let text = "permit (principal, action in Improv::Action::\"Read\", resource);";
    let groups = r#"{"staff": {"users": ["ann"]}}"#;
    assert_eq!(s.save_policies(Some((text, groups))).unwrap(), 1);
    let want = StoredPolicies {
        version: 1,
        text: text.into(),
        groups: groups.into(),
    };
    assert_eq!(s.load_policies().unwrap(), Some(want));
    assert_eq!(s.policy_version().unwrap(), 1);
    let e = s
        .save_policies(Some(("permit (", "")))
        .unwrap_err()
        .to_string();
    assert!(e.contains("are not valid"), "{e}");
    assert_eq!(s.save_policies(None).unwrap(), 2);
    assert_eq!(s.load_policies().unwrap(), None);
    assert_eq!(s.policy_version().unwrap(), 2);
    let audited: i64 = s
        .client
        .query_one(
            "SELECT count(*) FROM improv.policy_audit WHERE model = $1",
            &[&name],
        )
        .unwrap()
        .get(0);
    assert_eq!(audited, 2, "the set and the clear");
    s.client
        .execute("SELECT improv.drop_model($1)", &[&name])
        .unwrap();
}

/// Live TLS: needs `IMPROV_TEST_PG` and `IMPROV_TEST_PG_TLS`, a keyword/value
/// DSN to a Postgres with `ssl=on` whose certificate is valid for the DSN's
/// host and `pg.improv.test`, with `sslrootcert=` naming its CA, e.g.
/// `host=localhost user=improv password=improv dbname=improv_test
/// sslrootcert=/tmp/pg/ca.pem`. Returns the DSN without `host`, `hostaddr`,
/// `sslmode` and `sslrootcert`, the host, its address, and the CA file.
fn live_tls() -> Option<(String, String, String, String)> {
    if std::env::var("IMPROV_TEST_PG").is_err() {
        println!("skipped: IMPROV_TEST_PG not set");
        return None;
    }
    let Ok(dsn) = std::env::var("IMPROV_TEST_PG_TLS") else {
        println!("skipped: IMPROV_TEST_PG_TLS not set");
        return None;
    };
    assert!(
        !dsn.starts_with("postgres"),
        "IMPROV_TEST_PG_TLS must be keyword/value, not a URL"
    );
    let (rest, taken) = tls::take_params(&dsn, &["host", "hostaddr", "sslmode", "sslrootcert"])
        .expect("IMPROV_TEST_PG_TLS parses");
    let get = |k: &str| {
        taken
            .iter()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.clone())
    };
    let host = get("host").expect("IMPROV_TEST_PG_TLS has host=");
    let ca = get("sslrootcert").expect("IMPROV_TEST_PG_TLS has sslrootcert=");
    let port = rest
        .parse::<postgres::Config>()
        .unwrap()
        .get_ports()
        .first()
        .copied()
        .unwrap_or(5432);
    // The first address that answers: `localhost` may resolve to ::1 first
    // where the server listens on 127.0.0.1 only.
    let addr = std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), port))
        .unwrap()
        .find(|a| {
            std::net::TcpStream::connect_timeout(a, std::time::Duration::from_secs(5)).is_ok()
        })
        .expect("IMPROV_TEST_PG_TLS's host answers")
        .ip()
        .to_string();
    Some((rest, host, addr, ca))
}

/// The connection's TLS state, from the server's side.
fn ssl_in_use(c: &mut Client) -> bool {
    c.query_one(
        "SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()",
        &[],
    )
    .unwrap()
    .get(0)
}

fn tls_refusal(conn: &str) -> String {
    match tls::connect(conn) {
        Ok(_) => panic!("connected: {conn}"),
        Err(tls::ConnectError::Tls(m)) => m,
        Err(tls::ConnectError::Refused(m)) => panic!("refused before connecting: {m}"),
        Err(tls::ConnectError::Driver(e)) => panic!("not a TLS error: {e}"),
    }
}

#[test]
fn live_tls_verify_full_and_sslrootcert() {
    let Some((dsn, host, addr, ca)) = live_tls() else {
        return;
    };
    // sslrootcert trusts that CA; verify-full checks it and the name. SCRAM
    // must bind to the channel (channel_binding=require fails otherwise).
    for mode in ["verify-full", "require"] {
        let mut c = tls::connect(&format!(
            "{dsn} host={host} sslmode={mode} sslrootcert={ca} channel_binding=require"
        ))
        .map_err(|e| format!("{e:?}"))
        .unwrap();
        assert!(ssl_in_use(&mut c), "{mode}");
    }
    // verify-ca: any name, as long as the CA signed it.
    let mut c = tls::connect(&format!(
        "{dsn} host=wrong.improv.test hostaddr={addr} sslmode=verify-ca sslrootcert={ca}"
    ))
    .map_err(|e| format!("{e:?}"))
    .unwrap();
    assert!(ssl_in_use(&mut c));
    // The model store, through a URL with sslrootcert in its query.
    let name = format!("t_tls_{}", std::process::id());
    let url = format!(
        "postgres://{}?model={name}&sslmode=verify-full&sslrootcert={ca}",
        dsn_as_url_authority(&dsn, &host)
    );
    let mut s = PgModelStore::open(&url).unwrap();
    s.save_model(&sample()).unwrap();
    assert_eq!(s.load_model().unwrap(), sample());
    assert!(ssl_in_use(&mut s.client));
    s.client
        .execute("DELETE FROM improv.model WHERE name = $1", &[&name])
        .unwrap();
}

/// `user[:password]@host:port/dbname` of a keyword/value DSN, for a URL.
fn dsn_as_url_authority(dsn: &str, host: &str) -> String {
    let c: postgres::Config = dsn.parse().unwrap();
    let enc = |b: &[u8]| {
        percent_encoding::percent_encode(b, percent_encoding::NON_ALPHANUMERIC).to_string()
    };
    let user = enc(c.get_user().unwrap_or("postgres").as_bytes());
    let pw = c
        .get_password()
        .map(|p| format!(":{}", enc(p)))
        .unwrap_or_default();
    let port = c.get_ports().first().copied().unwrap_or(5432);
    let db = c
        .get_dbname()
        .map(|d| enc(d.as_bytes()))
        .unwrap_or_default();
    format!("{user}{pw}@{host}:{port}/{db}")
}

#[test]
fn live_tls_wrong_hostname_and_unknown_ca_are_refused() {
    let Some((dsn, host, addr, ca)) = live_tls() else {
        return;
    };
    let e = tls_refusal(&format!(
        "{dsn} host=wrong.improv.test hostaddr={addr} sslmode=verify-full sslrootcert={ca}"
    ));
    assert!(e.contains("is not valid for \"wrong.improv.test\""), "{e}");
    // A CA the server's certificate is not signed by (prefer: off the host).
    let other = tls::tests::Pki::new(&[&host]).ca_file("live-other");
    for (h, mode) in [
        (host.as_str(), "verify-full"),
        (host.as_str(), "verify-ca"),
        (host.as_str(), "require"),
        ("pg.improv.test", "prefer"),
    ] {
        let e = tls_refusal(&format!(
            "{dsn} host={h} hostaddr={addr} sslmode={mode} sslrootcert={}",
            tls::tests::quoted(&other)
        ));
        assert!(
            e.contains("not signed by a CA Improv trusts"),
            "{mode}: {e}"
        );
        for (_, secret) in tls::take_params(&dsn, &["password"]).unwrap().1 {
            assert!(!e.contains(&secret), "{e}");
        }
    }
    std::fs::remove_file(other).ok();
}

/// Off the host (here by name: `pg.improv.test` at the server's address),
/// `prefer` takes TLS though cleartext would be accepted, and verifies it;
/// on loopback, `prefer` stays cleartext, as libpq's does.
#[test]
fn live_tls_prefer_off_the_host_uses_tls() {
    let Some((dsn, _host, addr, ca)) = live_tls() else {
        return;
    };
    let mut c = tls::connect(&format!(
        "{dsn} host=pg.improv.test hostaddr={addr} sslrootcert={ca}"
    ))
    .map_err(|e| format!("{e:?}"))
    .unwrap();
    assert!(ssl_in_use(&mut c), "prefer off the host sent cleartext");
    if addr.parse::<std::net::IpAddr>().unwrap().is_loopback() {
        let mut c = tls::connect(&format!("{dsn} host={addr} sslmode=prefer"))
            .map_err(|e| format!("{e:?}"))
            .unwrap();
        assert!(!ssl_in_use(&mut c));
    }
    // An off-host name the certificate does not name: refused, not cleartext.
    let e = tls_refusal(&format!(
        "{dsn} host=wrong.improv.test hostaddr={addr} sslmode=prefer sslrootcert={ca}"
    ));
    assert!(e.contains("not valid for"), "{e}");
}

/// A listener hears its model's channel only, in order, the versions as
/// numbers (a payload that is not one is skipped); a timeout with nothing
/// is empty, and a killed connection is an error. (Without pg_improv
/// nothing notifies, so the test sends them; `tests/logical.sh` checks
/// pg_improv's.)
#[test]
fn a_listener_hears_its_models_notifications() {
    let Some(url) = live("listen") else { return };
    let mut s = PgModelStore::open(&url).unwrap();
    // A plain catalog sends nothing, and no measure is bound: none.
    let mut c = client();
    let has: bool = c
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM pg_trigger WHERE tgname = 'version_moved')",
            &[],
        )
        .unwrap()
        .get(0);
    assert_eq!(s.listen(&url).unwrap().is_some(), has);
    let (conn, _) = split_model_url(&url).unwrap();
    let mut l = Listener::connect(&conn, s.model_id, false).unwrap();
    let wait = std::time::Duration::from_millis(200);
    assert_eq!(l.wait(wait).unwrap(), Vec::<Heard>::new());
    let me = format!("improv_{}", s.model_id);
    c.batch_execute(&format!(
        "BEGIN; NOTIFY {me}, '7.2'; NOTIFY improv_0, '9.9'; NOTIFY {me}, 'x'; NOTIFY {me}, '8'; \
         NOTIFY {me}, '8.x'; COMMIT"
    ))
    .unwrap();
    let mut got = Vec::new();
    for _ in 0..20 {
        got.extend(l.wait(wait).unwrap());
        if got.len() >= 2 {
            break;
        }
    }
    let h = |tx, data| Heard { tx, data };
    assert_eq!(got, [h(7, 2), h(8, 0)]);
    // Killed: the next wait says so.
    let pid: i32 = l
        .client
        .query_one("SELECT pg_backend_pid()", &[])
        .unwrap()
        .get(0);
    c.execute("SELECT pg_terminate_backend($1)", &[&pid])
        .unwrap();
    let mut gone = false;
    for _ in 0..20 {
        if l.wait(wait).is_err() {
            gone = true;
            break;
        }
    }
    assert!(gone, "a terminated listener reports it");
    // A bad connection string is refused, without echoing it.
    let e = Listener::connect("host=127.0.0.1 port=1 password=s3cret", 1, true)
        .err()
        .unwrap();
    assert!(!e.to_string().contains("s3cret"), "{e}");
}
