//! The engine against itself and against a reference, over generated models.
//!
//! Formulas are drawn from the whole function registry, over inputs with a
//! third of their cells missing. Two properties hold for all of them:
//!
//! * the live engine, after edits and new items, holds what a fresh
//!   evaluation gives, on one worker or three;
//! * an element-wise formula, a fold or a recurrence has the cells, and the
//!   values, that [`Reference`] computes one coordinate at a time from the
//!   guide's rules. The two engine paths share their kernels, so the first
//!   property cannot see a rule both have wrong.
//!
//! Every model comes from its seed, which a failure prints with its formulas.
//! The `_long` tests run the same properties over many more seeds.

use improv_core_model::functions::{self, Arg, Kind, Over, Ret};
use improv_core_model::{
    parse_expr, CategoryId, Coordinate, DimensionSpec, Expr, FuncId, ItemId, Measure, MeasureId,
    MeasureKind, Model, Name, Value, ValueType,
};
use improv_engine::dataflow::{evaluate_with_workers, Evaluated};
use improv_engine::session::{Edit, Engine, Snapshot};
use improv_engine::{encode_coord, CellValue, CoordKey};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Range;
use ValueType::{Boolean as B, DateTime as D, Number as N, Text as T};

/// A tiny deterministic generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
    fn pick<'a, X>(&mut self, of: &'a [X]) -> &'a X {
        let i = self.below(of.len());
        &of[i]
    }
}

/// The categories, their size, and what their items are called: U is a
/// second role of T (the same names), K the landing category of a list.
const CATS: [(&str, u32, &str); 5] = [
    ("T", 5, "t"),
    ("P", 3, "p"),
    ("R", 2, "r"),
    ("U", 5, "t"),
    ("K", 3, "k"),
];

const INPUTS: [(&str, ValueType, &[&str]); 12] = [
    ("X", N, &["T", "P"]),
    ("Y", N, &["T", "P"]),
    ("Z", N, &["P"]),
    ("W", N, &["T"]),
    ("V", N, &["T", "P", "R"]),
    ("S", N, &[]),
    ("G", N, &["T", "U"]),
    ("B1", B, &["T", "P"]),
    ("B2", B, &["P"]),
    ("L", T, &["T", "P"]),
    ("L1", T, &["T"]),
    ("D1", D, &["T"]),
];

fn cat(name: &str) -> CategoryId {
    let i = CATS.iter().position(|c| c.0 == name);
    CategoryId(i.expect("a category") as u32 + 1)
}

fn date(ms: i64) -> Value {
    Value::DateTime(chrono::DateTime::from_timestamp_millis(ms).expect("in range"))
}

/// Something a formula can read: its text, type and categories.
#[derive(Clone)]
struct Leaf(String, ValueType, Vec<&'static str>);

struct Gen {
    rng: Rng,
    model: Model,
    leaves: Vec<Leaf>,
    /// Read more often than the other leaves, and present in the formula: a
    /// LAMBDA's parameters, a recurrence's own earlier value.
    own: Vec<Leaf>,
    /// Element-wise formulas only.
    flat: bool,
    targets: Vec<MeasureId>,
    text: Vec<String>,
}

impl Gen {
    fn new(seed: u64) -> Gen {
        let mut model = Model::new();
        for (name, n, item) in CATS {
            let c = cat(name);
            model.add_category(c, name);
            for i in 0..n {
                model.add_item(ItemId(c.0 * 1000 + i), c, format!("{item}{i}"));
            }
        }
        let mut g = Gen {
            rng: Rng(seed),
            model,
            leaves: Vec::new(),
            own: Vec::new(),
            flat: false,
            targets: Vec::new(),
            text: Vec::new(),
        };
        for (id, (name, ty, cats)) in (100..).map(MeasureId).zip(INPUTS) {
            g.model.add_measure(Measure {
                id,
                name: Name(name.into()),
                value_type: ty,
                categories: cats.iter().map(|c| cat(c)).collect(),
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
            g.leaves.push(Leaf(name.into(), ty, cats.to_vec()));
            for c in grid(&g.model, &g.model.measures[&id].categories) {
                if g.rng.chance(65) {
                    let v = g.value(ty);
                    g.model.set_input(id, c, v);
                }
            }
        }
        g
    }

    fn value(&mut self, ty: ValueType) -> Value {
        let r = &mut self.rng;
        match ty {
            N if r.chance(60) => Value::Number(r.below(9) as f64 - 3.0),
            N => Value::Number(*r.pick(&[0.0, -0.0, 0.5, 0.1, 1e-9, 1e16, -1e16, 1e300])),
            B => Value::Boolean(r.chance(50)),
            T => Value::Text((*r.pick(&["a", "b", "A", "", "ab", "10", "x y"])).into()),
            _ => date(*r.pick(&[0, 86_400_000, 951_782_400_000, 1_735_603_200_000])),
        }
    }

    fn literal(&mut self, ty: ValueType) -> String {
        let r = &mut self.rng;
        let of: &[&str] = match ty {
            N => &["0", "1", "2", "3", "0.5", "100", "-1"],
            B => &["TRUE", "FALSE"],
            T => &["\"a\"", "\"\"", "\"b\"", "\"10\""],
            _ => &["#2024-02-29#", "#1970-01-01#"],
        };
        (*r.pick(of)).into()
    }

    /// A leaf of type `ty`, over category `over` if given.
    fn leaf(&mut self, ty: ValueType, over: Option<&str>) -> Option<Leaf> {
        let fits = |l: &&Leaf| l.1 == ty && over.is_none_or(|c| l.2.contains(&c));
        let own: Vec<Leaf> = self.own.iter().filter(fits).cloned().collect();
        if over.is_none() && !own.is_empty() && self.rng.chance(50) {
            return Some(self.rng.pick(&own).clone());
        }
        let all: Vec<Leaf> = self.leaves.iter().filter(fits).cloned().collect();
        (!all.is_empty()).then(|| self.rng.pick(&all).clone())
    }

    /// An expression of type `ty`, `depth` operators deep at most.
    fn expr(&mut self, ty: ValueType, depth: usize) -> Option<String> {
        if depth == 0 || self.rng.chance(12) {
            return if self.rng.chance(80) {
                self.leaf(ty, None).map(|l| l.0)
            } else {
                Some(self.literal(ty))
            };
        }
        let d = depth - 1;
        Some(match self.rng.below(if self.flat { 12 } else { 18 }) {
            0 | 1 => {
                let (test, a, b) = (self.expr(B, d)?, self.expr(ty, d)?, self.expr(ty, d)?);
                format!("IF({test}, {a}, {b})")
            }
            2 => format!("IF({}, {})", self.expr(B, d)?, self.expr(ty, d)?),
            3 | 4 => format!("COALESCE({}, {})", self.expr(ty, d)?, self.expr(ty, d)?),
            5 => format!("IFERROR({}, {})", self.expr(ty, d)?, self.expr(ty, d)?),
            6 => self.scalar_call(ty, d)?,
            7..=11 => self.operator(ty, d)?,
            12..=14 => self.aggregate(ty)?,
            15 => format!("FILL({}, {})", self.leaf(ty, None)?.0, self.literal(ty)),
            16 => self.shift(ty)?,
            _ => self.positional(ty)?,
        })
    }

    fn operator(&mut self, ty: ValueType, d: usize) -> Option<String> {
        let (l, ops, r): (_, &[&str], _) = match ty {
            N => (N, &["+", "-", "*", "/", "^"], N),
            T => (T, &["&"], *self.rng.pick(&[N, T, B, D])),
            D => (D, &["+", "-"], N),
            _ if self.rng.chance(40) => (B, &["AND", "OR"], B),
            _ => {
                let of = *self.rng.pick(&[N, N, T, D, B]);
                (of, &["==", "<>", "<", ">=", ">", "<="], of)
            }
        };
        let op = *self.rng.pick(ops);
        Some(format!("({} {op} {})", self.expr(l, d)?, self.expr(r, d)?))
    }

    fn scalar_call(&mut self, ty: ValueType, d: usize) -> Option<String> {
        let defs: Vec<_> = functions::all()
            .filter(|f| f.kind == Kind::Scalar && f.ret == Ret::Fixed(ty))
            .filter(|f| f.category != functions::Category::Dimensional)
            .filter(|f| !["NOW", "TODAY"].contains(&f.name))
            .collect();
        let f = *self.rng.pick(&defs);
        let n = f.required
            + self
                .rng
                .below(f.params.len() + 1 - f.required.min(f.params.len()));
        let mut args = Vec::new();
        for i in 0..n {
            let ty = self.arg_type(f.param(i), N);
            args.push(if i > 0 && self.rng.chance(60) {
                self.literal(ty)
            } else {
                self.expr(ty, d)?
            });
        }
        Some(format!("{}({})", f.name, args.join(", ")))
    }

    fn arg_type(&mut self, a: Arg, any: ValueType) -> ValueType {
        match a {
            Arg::Number => N,
            Arg::Text => T,
            Arg::Boolean => B,
            Arg::Date => D,
            Arg::DateLike => *self.rng.pick(&[D, N]),
            _ => *self.rng.pick(&[any, any, N, T]),
        }
    }

    /// A reduction: half of them the common ones, half any in the registry.
    fn aggregate(&mut self, ty: ValueType) -> Option<String> {
        const COMMON: [&str; 14] = [
            "SUM",
            "AVERAGE",
            "MIN",
            "MAX",
            "COUNT",
            "PRODUCT",
            "RANK",
            "FIRST",
            "LAST",
            "SORT",
            "TEXTJOIN",
            "XLOOKUP",
            "SUMPRODUCT",
            "COUNTIF",
        ];
        let common = self.rng.chance(50);
        let defs: Vec<_> = functions::all()
            .filter(|f| f.kind.reduces() && (!common || COMMON.contains(&f.name)))
            .collect();
        let f = *self.rng.pick(&defs);
        let over = *self.rng.pick(&["T", "T", "P", "R"]);
        let n = f.required
            + self
                .rng
                .below(f.params.len() + 1 - f.required.min(f.params.len()));
        let reduced = |i: usize| match f.over {
            Over::Leading(_) => i < f.required,
            _ => f.over.contains(i),
        };
        // OVER follows the first reduced argument, or the last leading one.
        let mut at = (0..n).filter(|i| reduced(*i));
        let at = match f.over {
            Over::Leading(_) => at.next_back(),
            _ => at.next(),
        };
        let mut args = Vec::new();
        for i in 0..n {
            let arg = self.arg_type(f.param(i), ty);
            if !reduced(i) {
                args.push(if self.rng.chance(80) {
                    self.literal(arg)
                } else {
                    self.leaf(arg, None)?.0
                });
                continue;
            }
            let mut text = self.leaf(arg, Some(over))?.0;
            if Some(i) == at {
                text += &format!(" OVER {over}");
                if f.kind == Kind::Aggregate && self.rng.chance(20) {
                    let windows = ["[FIRST..THIS]", "[THIS-1..THIS]", "[THIS+1..LAST]"];
                    text += *self.rng.pick(&windows);
                }
                if self.rng.chance(20) {
                    text += &format!(" WHERE {}", self.expr(B, 1)?);
                }
            }
            args.push(text);
        }
        let into = if f.kind == Kind::Array { " INTO K" } else { "" };
        Some(format!("{}({}{into})", f.name, args.join(", ")))
    }

    fn shift(&mut self, ty: ValueType) -> Option<String> {
        let Leaf(x, _, cats) = self.leaf(ty, None)?;
        let c = *self.rng.pick(cats.get(..).filter(|c| !c.is_empty())?);
        let (f, n) = (*self.rng.pick(&["PREV", "NEXT"]), self.rng.below(3));
        Some(match self.rng.below(3) {
            0 => format!("{f}({x}, {c}, {n})"),
            1 => format!("{f}({x}, {c}, {n}, {})", self.literal(ty)),
            _ => format!("{f}({x}, {c}, {n}, {})", self.leaf(ty, None)?.0),
        })
    }

    fn positional(&mut self, ty: ValueType) -> Option<String> {
        if self.rng.chance(40) {
            let Leaf(x, _, cats) = self.leaf(ty, Some("T"))?;
            return Some(if cats.contains(&"U") {
                format!("SWAP({x}, T, U)")
            } else {
                format!("RELABEL({x}, T, U)")
            });
        }
        let of: &[&str] = match ty {
            N => &[
                "POSITION(T)",
                "@ITEMCOUNT(P)",
                "POSITION(P) * 10 + POSITION(T)",
            ],
            T => &["@ITEM(T)", "@ITEM(P)"],
            _ => return None,
        };
        Some((*self.rng.pick(of)).into())
    }

    /// A body that reads one of `own` at least, element-wise if `flat`.
    fn body(&mut self, ty: ValueType, own: Vec<Leaf>, flat: bool) -> Option<String> {
        let name = own[0].0.clone();
        (self.own, self.flat) = (own, flat);
        let depth = 1 + self.rng.below(3);
        let e = self.expr(ty, depth);
        (self.own, self.flat) = (Vec::new(), false);
        e.filter(|e| e.contains(&name))
    }

    /// The text of a new measure called `name`.
    fn formula(&mut self, name: &str) -> Option<String> {
        let ty = *self.rng.pick(&[N, N, N, B, T, D]);
        let leaf = |s: &str| Leaf(s.into(), ty, vec![]);
        match self.rng.below(10) {
            0 | 1 => {
                let init = self.literal(ty);
                let x = self.leaf(ty, Some("T"))?.0;
                let f = *self.rng.pick(&["SCAN", "REDUCE"]);
                let e = self.body(ty, vec![leaf("aa"), leaf("vv")], true)?;
                Some(format!("{f}({init}, {x} OVER T, LAMBDA(aa, vv, {e}))"))
            }
            2 | 3 => {
                let n = 1 + self.rng.below(2);
                let earlier = match self.rng.below(3) {
                    0 => format!("PREV({name}, T, {n})"),
                    1 => format!("PREV({name}, T, {n}, {})", self.literal(ty)),
                    _ => format!("PREV({name}, T, {n}, {})", self.leaf(ty, None)?.0),
                };
                self.body(ty, vec![leaf(&earlier)], true)
            }
            4 => {
                let x = self.leaf(ty, None)?.0;
                let e = self.body(ty, vec![leaf("rr")], false)?;
                let n = *self.rng.pick(&[1, 2, 5, 30]);
                Some(format!("FIXPOINT({x}, LAMBDA(rr, {e}), {n}, 0.001)"))
            }
            _ => {
                let depth = 1 + self.rng.below(3);
                self.expr(ty, depth)
            }
        }
    }

    /// Define `n` measures, each of a formula that compiles.
    fn define(&mut self, n: u32) {
        while self.targets.len() < n as usize {
            let id = MeasureId(200 + self.targets.len() as u32);
            let name = format!("F{}", id.0);
            let Some(text) = self.formula(&name) else {
                continue;
            };
            let Ok(f) = parse_expr(&self.model.with_provisional(id, &name), &text) else {
                continue;
            };
            let shape = improv_engine::compiler::derived_shape(&self.model, id, &name, &f);
            let Some((ty, cats)) = shape.ok().filter(|s| s.1.len() < 5) else {
                continue;
            };
            let names = cats.iter().map(|c| CATS[c.0 as usize - 1].0).collect();
            self.leaves.push(Leaf(name.clone(), ty, names));
            self.text.push(format!("{name} = {text}"));
            self.targets.push(id);
            self.model.add_measure(Measure {
                id,
                name: Name(name),
                value_type: ty,
                categories: cats,
                kind: MeasureKind::Derived(f),
                description: None,
                format: None,
            });
        }
    }

    /// One to five changes of input cells, made to the model too.
    fn edits(&mut self) -> Vec<Edit> {
        let n = 1 + self.rng.below(5);
        (0..n)
            .map(|_| {
                let i = self.rng.below(INPUTS.len());
                let measure = MeasureId(100 + i as u32);
                let cells = grid(&self.model, &self.model.measures[&measure].categories);
                // Often a new item's, which come last.
                let from = if self.rng.chance(30) {
                    cells.len() - 1
                } else {
                    0
                };
                let at = from + self.rng.below(cells.len() - from);
                let (c, at) = (cells[at].clone(), (measure, cells[at].clone()));
                let value = (!self.rng.chance(35)).then(|| self.value(INPUTS[i].1));
                match &value {
                    Some(v) => self.model.set_input(measure, c.clone(), v.clone()),
                    None => drop(self.model.inputs.remove(&at)),
                }
                Edit {
                    measure,
                    coord: encode_coord(&c),
                    value: value.as_ref().and_then(CellValue::from_model_value),
                }
            })
            .collect()
    }

    fn evaluate(&self, workers: usize) -> Evaluated {
        evaluate_with_workers(&self.model, &self.targets, workers).expect("evaluates")
    }

    /// Measure `id`'s first cell, in key order, that differs.
    fn same(&self, id: MeasureId, what: &str, got: &Cells, want: &Cells) {
        let mut keys: BTreeSet<&CoordKey> = got.keys().collect();
        keys.extend(want.keys());
        for k in keys {
            let item = |i: u32| self.model.items[&ItemId(i)].name.0.as_str();
            let at: Vec<&str> = k.iter().map(|(_, i)| item(*i)).collect();
            assert_eq!(
                got.get(k),
                want.get(k),
                "{what}, at {}, of\n{}",
                at.join("/"),
                self.text[..=(id.0 - 200) as usize].join("\n")
            );
        }
    }
}

type Cells = HashMap<CoordKey, CellValue>;

/// Every coordinate over `cats`.
fn grid(m: &Model, cats: &[CategoryId]) -> Vec<Coordinate> {
    cats.iter().fold(vec![Coordinate::new()], |acc, c| {
        let items = &m.categories[c].items;
        acc.iter()
            .flat_map(|at| items.iter().map(|i| at.clone().with(*c, *i)))
            .collect()
    })
}

type Cats = BTreeSet<CategoryId>;

/// What one formula gives, a coordinate at a time, from the guide's rules.
/// The measures it reads have the cells the engine gave them.
struct Reference<'a> {
    model: &'a Model,
    out: &'a Evaluated,
    me: MeasureId,
    /// The measure's own values so far (a recurrence), or the accumulator
    /// and the value a fold is at.
    done: HashMap<Coordinate, CellValue>,
    fold: HashMap<MeasureId, (CellValue, Cats)>,
}

/// A value and the categories the cells it came from range over; what a
/// formula has fewer of than its type says comes from another cell.
type At = Option<(CellValue, Cats)>;

impl<'a> Reference<'a> {
    fn new(g: &'a Gen, out: &'a Evaluated, me: MeasureId) -> Self {
        Reference {
            model: &g.model,
            out,
            me,
            done: HashMap::new(),
            fold: HashMap::new(),
        }
    }

    /// The measure's cells, or `None` for a formula it has no rule for.
    fn cells(mut self) -> Option<Cells> {
        let m = &self.model.measures[&self.me];
        let MeasureKind::Derived(f) = &m.kind else {
            unreachable!("a target")
        };
        if let Expr::Call(id, args) = &f.expr {
            if let "SCAN" | "REDUCE" = name(*id) {
                return Some(self.folded(name(*id) == "SCAN", args));
            }
        }
        if !known(&f.expr) {
            return None;
        }
        let all: Cats = m.categories.iter().copied().collect();
        let mut out = Cells::new();
        // Items in order within each group: `grid` varies the last fastest.
        for c in grid(self.model, &m.categories) {
            if let Some((v, cats)) = self.at(&f.expr, &c, false) {
                assert_eq!(cats, all, "the reference knows every category");
                out.insert(encode_coord(&c), v.clone());
                self.done.insert(c, v);
            }
        }
        Some(out)
    }

    /// `SCAN(init, x OVER t, body)`, or its last values.
    fn folded(&mut self, scan: bool, args: &[Expr]) -> Cells {
        let Expr::Ref(x, spec) = &args[1] else {
            unreachable!("x OVER t")
        };
        let t = spec.over[0];
        let own = self.model.measures[x].categories.clone();
        let group: Vec<CategoryId> = own.iter().copied().filter(|c| *c != t).collect();
        let [acc, val] = [0, 1].map(|i| functions::lambda_slot(0, i));
        let mut out = Cells::new();
        for g in grid(self.model, &group) {
            let mut last: Option<CellValue> = None;
            for i in &self.model.categories[&t].items {
                let c = g.clone().with(t, *i);
                let Some(v) = self.read(*x, &c) else { continue };
                let all = v.1.clone();
                self.fold = HashMap::from([(val, v)]);
                let start = match last.clone() {
                    Some(v) => Some(v),
                    None => self.at(&args[0], &c, false).map(|v| v.0),
                };
                self.fold.extend(start.map(|v| (acc, (v, all))));
                if let Some((v, _)) = self.at(&args[2], &c, false) {
                    last = Some(v.clone());
                    if scan {
                        out.insert(encode_coord(&c), v);
                    }
                }
            }
            if let Some(v) = last.filter(|_| !scan) {
                out.insert(encode_coord(&g), v);
            }
        }
        out
    }

    fn read(&self, m: MeasureId, at: &Coordinate) -> At {
        let cats = &self.model.measures[&m].categories;
        let c = Coordinate::from_pairs(cats.iter().map(|c| (*c, at.get(*c).expect("a dim"))));
        let v = if self.model.measures[&m].is_input() {
            CellValue::from_model_value(self.model.inputs.get(&(m, c))?)
        } else {
            self.out.get(&m)?.get(&encode_coord(&c)).cloned()
        };
        Some((v?, cats.iter().copied().collect()))
    }

    /// The categories `e` ranges over.
    fn dims(&self, e: &Expr) -> Cats {
        match e {
            Expr::Ref(m, _) if self.model.measures.contains_key(m) => {
                self.model.measures[m].categories.iter().copied().collect()
            }
            // A fold's parameters range over the folded measure's categories.
            Expr::Ref(m, _) => self.fold.get(m).map_or_else(Cats::new, |v| v.1.clone()),
            Expr::Literal(_) | Expr::Category(_) => Cats::new(),
            Expr::UnaryOp(_, a) => self.dims(a),
            Expr::BinaryOp(_, a, b) => &self.dims(a) | &self.dims(b),
            // The measure's own earlier value ranges where its default does,
            // until it exists.
            Expr::Call(f, args) if name(*f) == "PREV" && self.is_me(&args[0]) => {
                args.get(3).map_or_else(Cats::new, |d| self.dims(d))
            }
            Expr::Call(f, args) if name(*f) == "POSITION" || name(*f) == "@ITEM" => {
                args.iter().filter_map(category).collect()
            }
            Expr::Call(_, args) => args.iter().fold(Cats::new(), |a, e| &a | &self.dims(e)),
        }
    }

    fn is_me(&self, e: &Expr) -> bool {
        matches!(e, Expr::Ref(m, _) if *m == self.me)
    }

    /// `e` at `c`. With `shape`, only where it has cells matters: an earlier
    /// value that does not exist does not keep its formula from having one.
    fn at(&self, e: &Expr, c: &Coordinate, shape: bool) -> At {
        match e {
            Expr::Literal(v) => Some((CellValue::from_model_value(v)?, Cats::new())),
            Expr::Ref(m, _) if functions::lambda_slot_of(*m).is_some() => self
                .fold
                .get(m)
                .cloned()
                .or(shape.then_some((CellValue::Err(7), Cats::new()))),
            Expr::Ref(m, _) => self.read(*m, c),
            Expr::UnaryOp(_, a) => self.strict(e, &[a], c, shape),
            Expr::BinaryOp(_, a, b) => self.strict(e, &[a, b], c, shape),
            Expr::Category(_) => unreachable!("a function's argument"),
            Expr::Call(f, args) => match (name(*f), args.as_slice()) {
                ("IF", [t, a, b @ ..]) => {
                    let t = self.at(t, c, shape)?;
                    self.choose(e, t, a, b.first(), c, shape)
                }
                ("IFERROR", [v, alt]) => {
                    let (x, cats) = self.at(v, c, shape)?;
                    let bad = matches!(x, CellValue::Err(_));
                    self.choose(e, (CellValue::Bool(bad), cats), alt, Some(v), c, shape)
                }
                ("COALESCE", args) => {
                    let (v, cats) = args.iter().find_map(|a| self.at(a, c, shape))?;
                    let others = args.iter().filter_map(|a| self.at(a, c, true));
                    Some((v, self.whole(e, cats, others.map(|a| a.1).collect())?))
                }
                ("FILL", [x, d]) => self
                    .at(x, c, shape)
                    .or_else(|| Some((self.at(d, c, shape)?.0, self.dims(x)))),
                ("POSITION", [t]) => {
                    let t = category(t).expect("POSITION(t)");
                    let i = self.position(t, c) + 1;
                    Some((CellValue::num(i as f64), Cats::from([t])))
                }
                (way @ ("PREV" | "NEXT"), args) => self.shifted(way == "NEXT", args, c, shape),
                (_, args) => self.strict(e, &args.iter().collect::<Vec<_>>(), c, shape),
            },
        }
    }

    /// An operator or function: a value where every argument has one.
    fn strict(&self, e: &Expr, args: &[&Expr], c: &Coordinate, shape: bool) -> At {
        let ids: Vec<MeasureId> = (0..args.len() as u32).map(MeasureId).collect();
        let r = |i: usize| Expr::Ref(ids[i], DimensionSpec::default());
        let one = match e {
            Expr::UnaryOp(op, _) => Expr::UnaryOp(*op, Box::new(r(0))),
            Expr::BinaryOp(op, ..) => Expr::BinaryOp(*op, Box::new(r(0)), Box::new(r(1))),
            Expr::Call(f, _) => Expr::Call(*f, (0..args.len()).map(r).collect()),
            _ => unreachable!("an operator or a call"),
        };
        let (mut env, mut cats) = (HashMap::new(), Cats::new());
        for (id, a) in ids.iter().zip(args) {
            let (v, on) = self.at(a, c, shape)?;
            env.insert(*id, v);
            cats.extend(on);
        }
        let v = improv_engine::scalar::eval(&one, &env).expect("a scalar operation")?;
        Some((v, cats))
    }

    /// An IF whose test is `t`: the selected branch's value, where the
    /// categories the two lack are another branch's.
    fn choose(
        &self,
        e: &Expr,
        (t, on): (CellValue, Cats),
        a: &Expr,
        b: Option<&Expr>,
        c: &Coordinate,
        shape: bool,
    ) -> At {
        let (v, mine) = match t {
            CellValue::Bool(true) => self.at(a, c, shape)?,
            CellValue::Bool(false) => self.at(b?, c, shape)?,
            CellValue::Err(_) => (t, Cats::new()),
            _ => return None,
        };
        let sides = [Some(a), b].into_iter().flatten();
        let sides = sides.filter_map(|x| self.at(x, c, true));
        let sides = sides.map(|x| &x.1 | &on).collect();
        Some((v, self.whole(e, &mine | &on, sides)?))
    }

    /// The categories of a value of `e` whose own are `mine`: what they lack
    /// of `e`'s, one of `others` must have here.
    fn whole(&self, e: &Expr, mine: Cats, others: Vec<Cats>) -> Option<Cats> {
        let want = self.dims(e);
        let all = |s: &Cats| s.is_superset(&want);
        (all(&mine) || others.iter().any(all)).then(|| &mine | &want)
    }

    fn position(&self, t: CategoryId, c: &Coordinate) -> usize {
        let items = &self.model.categories[&t].items;
        items
            .iter()
            .position(|i| Some(*i) == c.get(t))
            .expect("an item")
    }

    fn shifted(&self, next: bool, args: &[Expr], c: &Coordinate, shape: bool) -> At {
        let t = category(&args[1]).expect("PREV(x, t)");
        let n = match args.get(2) {
            Some(Expr::Literal(Value::Number(n))) => *n as i64,
            _ => 1,
        };
        let at = self.position(t, c) as i64 + if next { n } else { -n };
        let items = &self.model.categories[&t].items;
        let there = usize::try_from(at).ok().and_then(|i| items.get(i));
        let there = there.map(|i| c.clone().with(t, *i));
        let default = args.get(3);
        if self.is_me(&args[0]) {
            let all = self.model.measures[&self.me].categories.iter().copied();
            return match (there.and_then(|c| self.done.get(&c)), default) {
                (Some(v), _) => Some((v.clone(), all.collect())),
                (None, Some(d)) => self.at(d, c, shape),
                (None, None) => shape.then_some((CellValue::Err(7), Cats::new())),
            };
        }
        let Some((v, cats)) = there.and_then(|c| self.at(&args[0], &c, shape)) else {
            let (_, cats) = self.at(&args[0], c, shape)?;
            return Some((self.at(default?, c, shape)?.0, cats));
        };
        Some((v, cats))
    }
}

fn name(f: FuncId) -> &'static str {
    functions::by_id(f).map_or("", |d| d.name)
}

fn category(e: &Expr) -> Option<CategoryId> {
    match e {
        Expr::Category(c) => Some(*c),
        _ => None,
    }
}

/// Whether [`Reference`] has a rule for every part of `e`.
fn known(e: &Expr) -> bool {
    match e {
        Expr::Literal(_) | Expr::Category(_) => true,
        Expr::Ref(_, s) => s.over.is_empty(),
        Expr::UnaryOp(_, a) => known(a),
        Expr::BinaryOp(_, a, b) => known(a) && known(b),
        Expr::Call(f, args) => {
            let rule = match functions::by_id(*f).map(|d| (d.kind, d.name, d.category)) {
                Some((_, "IF" | "IFERROR" | "COALESCE" | "FILL", _)) => true,
                Some((_, "POSITION" | "PREV" | "NEXT", _)) => true,
                Some((Kind::Scalar, _, c)) => c != functions::Category::Dimensional,
                _ => false,
            };
            rule && args.iter().all(known)
        }
    }
}

fn cells_of(s: &Snapshot, id: MeasureId) -> Cells {
    s.get(&id).map(|c| (**c).clone()).unwrap_or_default()
}

fn live_is_fresh(seeds: Range<u64>) {
    for seed in seeds {
        let mut g = Gen::new(seed);
        g.define(6);
        let (mut live, snap) = Engine::new(&g.model, &g.targets).expect("builds");
        let mut view: BTreeMap<MeasureId, Cells> = BTreeMap::new();
        for id in &g.targets {
            view.insert(*id, cells_of(&snap, *id));
        }
        drop(snap);
        for round in 0..5 {
            if round == 3 {
                let c = cat(g.rng.pick(&["T", "P", "R"]));
                g.model.add_item(ItemId(c.0 * 1000 + 500), c, "new");
                if !live.serves(&g.model).expect("compiles") {
                    live = Engine::new(&g.model, &g.targets).expect("builds").0;
                    let snap = live.snapshot().expect("a snapshot");
                    view = g
                        .targets
                        .iter()
                        .map(|id| (*id, cells_of(&snap, *id)))
                        .collect();
                }
            }
            if round > 0 {
                for (id, changes) in live.apply_delta(g.edits()).expect("applies") {
                    let cells = view.get_mut(&id).expect("a target");
                    for c in changes {
                        match c.new {
                            Some(v) => cells.insert(c.coord, v),
                            None => cells.remove(&c.coord),
                        };
                    }
                }
            }
            let snap = live.snapshot().expect("a snapshot");
            let workers = if round == 4 { 3 } else { 1 };
            let fresh = g.evaluate(workers);
            for id in &g.targets {
                let fresh = fresh.get(id).cloned().unwrap_or_default();
                let what = format!("seed {seed}, round {round}: live against fresh");
                g.same(*id, &what, &cells_of(&snap, *id), &fresh);
                let what = format!("seed {seed}, round {round}: changes against snapshot");
                g.same(*id, &what, &view[id], &fresh);
            }
        }
    }
}

/// Returns how many formulas the reference had rules for.
fn engine_is_reference(seeds: Range<u64>) -> usize {
    let mut checked = 0;
    for seed in seeds {
        let mut g = Gen::new(seed);
        g.define(8);
        let out = g.evaluate(1);
        for id in &g.targets {
            if let Some(want) = Reference::new(&g, &out, *id).cells() {
                let got = out.get(id).cloned().unwrap_or_default();
                g.same(
                    *id,
                    &format!("seed {seed}: engine against reference"),
                    &got,
                    &want,
                );
                checked += 1;
            }
        }
    }
    checked
}

#[test]
fn the_live_engine_is_a_fresh_evaluation() {
    live_is_fresh(0..60);
}

#[test]
fn the_engine_follows_the_guides_rules_at_every_coordinate() {
    let checked = engine_is_reference(0..150);
    assert!(checked > 500, "only {checked} formulas had rules");
}

#[test]
#[ignore = "minutes; cargo test --release -p improv_engine --test differential -- --ignored"]
fn the_live_engine_is_a_fresh_evaluation_long() {
    live_is_fresh(1000..11_000);
}

#[test]
#[ignore = "minutes; cargo test --release -p improv_engine --test differential -- --ignored"]
fn the_engine_follows_the_guides_rules_at_every_coordinate_long() {
    engine_is_reference(1000..41_000);
}
