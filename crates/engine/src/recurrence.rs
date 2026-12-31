//! Recurrences along a category: `Bal = PREV(Bal, T, 1, Open) + Flow`, and
//! the folds `SCAN` and `REDUCE`, whose accumulator is the earlier value.
//!
//! The items of a group (a coordinate of the other categories) are computed
//! in order, each from the cells the formula reads there and from the
//! measure's own earlier values. A read is matched to its group and item, not
//! joined with the other reads: a cell that is missing in a branch an `IF`
//! does not select then costs nothing, and [`eval_at`] decides where the
//! formula has a cell, by the rules it has outside a recurrence.

use crate::builtins::err;
use crate::compiler::{desugar_lazy, lazy};
use crate::dataflow::{project, union_keys, Coll};
use crate::scalar::{eval_at, Cats, Cells, OWN};
use crate::{CellValue, CoordKey};
use differential_dataflow::VecCollection;
use improv_core_model::functions::{self, Kind};
use improv_core_model::{CategoryId, Expr, ItemId, MeasureId};
use std::collections::HashMap;

/// A recurrence's own earlier value as its formula names it: the placeholder,
/// how many items back, and what to read where there is none.
pub(crate) type Slot = (MeasureId, i64, Option<Expr>);

/// A set of groups.
type Groups<'s> = VecCollection<'s, u64, CoordKey, isize>;

/// A cell a group reads: its item (position, then id; `None` for a measure
/// without the category, which holds for every item), the read's index, the
/// value. Rows sort by item.
type Row = (Option<(u32, u32)>, u32, CellValue);

/// A recurrence, ready to run (see `PlanNodeKind::Recurrence`).
pub(crate) struct Scan {
    body: Expr,
    slots: Vec<Slot>,
    fold: bool,
    /// The measure's categories, in the order of their bits in a [`Cats`].
    cats: Vec<u32>,
    cat: u32,
    order: Vec<u32>,
    /// Each measure read, with the categories it ranges over.
    reads: Vec<(MeasureId, Cats)>,
}

impl Scan {
    pub(crate) fn new(
        (body, slots, fold): (&Expr, &[Slot], bool),
        dim: &[CategoryId],
        (cat, order): (CategoryId, &[ItemId]),
        reads: &[(MeasureId, &[CategoryId])],
    ) -> Self {
        let mut scan = Scan {
            body: body.clone(),
            slots: slots.to_vec(),
            fold,
            cats: dim.iter().map(|c| c.0).collect(),
            cat: cat.0,
            order: order.iter().map(|i| i.0).collect(),
            reads: Vec::new(),
        };
        scan.reads = reads
            .iter()
            .map(|(m, cs)| (*m, cs.iter().fold(0, |acc, c| acc | scan.bit(c.0))))
            .collect();
        scan
    }

    // shortcut: a measure's categories past the 62nd share one bit, so a read
    // of one counts as all of them; widen `Cats` if a measure ever has more.
    fn bit(&self, c: u32) -> Cats {
        let i = self.cats.iter().position(|x| *x == c);
        i.map_or(0, |i| 1 << i.min(62))
    }

    /// The categories `e` ranges over: those of the measures it reads. An
    /// earlier value's are its default's; a fold's accumulator, which exists
    /// only where the folded measure has a cell, has all of them.
    fn dims(&self, e: &Expr) -> Cats {
        let all = |es: &[Expr]| es.iter().fold(0, |acc, e| acc | self.dims(e));
        match e {
            Expr::Literal(_) | Expr::Category(_) => 0,
            Expr::Ref(m, _) => match self.slot(*m) {
                Some(_) if self.fold => self.cats.iter().fold(0, |acc, c| acc | self.bit(*c)),
                Some((_, _, d)) => d.as_ref().map_or(0, |d| self.dims(d)),
                None => self.read(*m).map_or(0, |i| self.reads[i].1),
            },
            Expr::UnaryOp(_, a) => self.dims(a),
            Expr::BinaryOp(_, a, b) => self.dims(a) | self.dims(b),
            Expr::Call(_, args) => all(args),
        }
    }

    fn slot(&self, m: MeasureId) -> Option<&Slot> {
        self.slots.iter().find(|s| s.0 == m)
    }

    fn read(&self, m: MeasureId) -> Option<usize> {
        self.reads.iter().position(|r| r.0 == m)
    }

    /// Whether `e` has a value only at an item where some measure it reads
    /// has a cell. If not (`COALESCE(X, PREV(Bal, T))` carries the last value
    /// on), every item of the category must be tried.
    fn needs_a_cell_per_item(&self, e: &Expr) -> bool {
        match e {
            Expr::Literal(_) | Expr::Category(_) => false,
            Expr::Ref(m, _) => self
                .read(*m)
                .is_some_and(|i| self.reads[i].1 & self.bit(self.cat) != 0),
            Expr::UnaryOp(_, a) => self.needs_a_cell_per_item(a),
            Expr::BinaryOp(_, a, b) => {
                self.needs_a_cell_per_item(a) || self.needs_a_cell_per_item(b)
            }
            // An error in the test is a value without either branch.
            Expr::Call(f, args) if f.0 == lazy::IF => self.needs_a_cell_per_item(&args[0]),
            Expr::Call(f, args) if f.0 == lazy::COALESCE => {
                args.iter().all(|a| self.needs_a_cell_per_item(a))
            }
            Expr::Call(f, args) => match lazily(*f, args) {
                Some(e) => self.needs_a_cell_per_item(&e),
                None => args.iter().any(|a| self.needs_a_cell_per_item(a)),
            },
        }
    }

    /// One group's cells, from its rows in item order.
    fn run(
        &self,
        every_item: bool,
        input: &[(&Row, isize)],
        out: &mut Vec<((u32, CellValue), isize)>,
    ) {
        let rows: Vec<&Row> = input.iter().filter(|(_, n)| *n > 0).map(|r| r.0).collect();
        let (whole, along) = rows.split_at(rows.partition_point(|r| r.0.is_none()));
        let mut fixed: Vec<Option<&CellValue>> = vec![None; self.reads.len()];
        for (_, i, v) in whole {
            fixed[*i as usize] = Some(v);
        }
        let mut items: Vec<((u32, u32), &[&Row])> = along
            .chunk_by(|a, b| a.0 == b.0)
            .filter_map(|c| Some((c[0].0?, c)))
            .collect();
        if every_item {
            let bare: Vec<(u32, u32)> = (0u32..)
                .zip(self.order.iter().copied())
                .filter(|at| items.binary_search_by_key(at, |i| i.0).is_err())
                .collect();
            items.extend(bare.into_iter().map(|at| (at, &[] as &[&Row])));
            items.sort_unstable_by_key(|i| i.0);
        }
        // By position; a fold keeps its last value under one key, so an item
        // it has no value at does not come between two it has.
        let mut done: HashMap<i64, CellValue> = HashMap::new();
        for ((pos, item), cells) in items {
            let mut vals = fixed.clone();
            for (_, i, v) in cells {
                vals[*i as usize] = Some(v);
            }
            if self.fold && vals[0].is_none() {
                continue;
            }
            let key = |back: i64| if self.fold { 0 } else { i64::from(pos) - back };
            let at = At {
                scan: self,
                vals: &vals,
                earlier: &|back| done.get(&key(back)),
            };
            if let Some((v, _)) = eval_at(&self.body, &at, false) {
                done.insert(key(0), v.clone());
                out.push(((item, v), 1));
            }
        }
    }
}

/// The nested-`IF` form of a lazy call other than `IF` and `COALESCE`.
fn lazily(f: improv_core_model::FuncId, args: &[Expr]) -> Option<Expr> {
    let lazy = functions::by_id(f).is_some_and(|d| d.kind == Kind::Lazy);
    lazy.then(|| desugar_lazy(f, args).ok()).flatten()
}

/// What a recurrence's formula reads at one item.
struct At<'a> {
    scan: &'a Scan,
    /// Per read, its cell here.
    vals: &'a [Option<&'a CellValue>],
    /// The measure's value some items back.
    earlier: &'a dyn Fn(i64) -> Option<&'a CellValue>,
}

impl Cells for At<'_> {
    fn get(&self, m: MeasureId, probe: bool) -> Option<(CellValue, Cats)> {
        if let Some((_, back, default)) = self.scan.slot(m) {
            return match ((self.earlier)(*back), default) {
                (Some(v), _) => Some((v.clone(), OWN)),
                // A fold runs only where the folded measure has a cell, so
                // its accumulator has every category from the start.
                (None, Some(d)) if self.scan.fold => eval_at(d, self, probe).map(|(v, _)| (v, OWN)),
                (None, Some(d)) => eval_at(d, self, probe),
                (None, None) => probe.then_some((CellValue::Err(err::NA), 0)),
            };
        }
        let i = self.scan.read(m)?;
        Some((self.vals[i]?.clone(), self.scan.reads[i].1))
    }

    fn dims(&self, e: &Expr) -> Cats {
        self.scan.dims(e)
    }
}

/// The cells of `scan`, whose reads' cells are `colls`.
pub(crate) fn build<'s>(scan: Scan, colls: &[Coll<'s>]) -> Coll<'s> {
    let cat = scan.cat;
    let group: Vec<u32> = scan.cats.iter().copied().filter(|c| *c != cat).collect();
    let all = group.iter().fold(0, |acc, c| acc | scan.bit(*c));
    // A read without some of the group's categories holds for every group
    // that agrees with it, so those must be known.
    let groups = scan.reads.iter().any(|r| r.1 & all != all).then(|| {
        let from = Source {
            scan: &scan,
            colls,
            all,
        };
        let g = if scan.fold {
            from.read(0)
        } else {
            from.of(&scan.body)
        };
        g.filter(|(cats, _)| *cats == all).map(|(_, g)| g)
    });
    let groups = groups.flatten();
    let pos: HashMap<u32, u32> = scan.order.iter().copied().zip(0u32..).collect();
    let mut rows = None::<VecCollection<'s, u64, (CoordKey, Row), isize>>;
    for (i, (c, (_, cats))) in colls.iter().zip(&scan.reads).enumerate() {
        let (pos, on) = (pos.clone(), group.clone());
        let mine = c.clone().map(move |(k, v)| {
            let item = k.iter().find(|(c, _)| *c == cat).map(|(_, i)| *i);
            // An item the model does not list sorts after the others, by id.
            let at = |i: u32| (pos.get(&i).copied().unwrap_or(u32::MAX / 2 + i), i);
            (project(&k, &on), (item.map(at), i as u32, v))
        });
        let mine = if cats & all == all {
            mine
        } else if let Some(g) = &groups {
            let keys: Vec<u32> = group
                .iter()
                .copied()
                .filter(|c| cats & scan.bit(*c) != 0)
                .collect();
            g.clone()
                .map(move |g| (project(&g, &keys), g))
                .join(mine)
                .map(|(_, (g, row))| (g, row))
        } else {
            // No group can hold a first value, so none has a cell.
            continue;
        };
        rows = Some(match rows {
            Some(acc) => acc.concat(mine),
            None => mine,
        });
    }
    let Some(rows) = rows else {
        return colls[0].clone().filter(|_| false);
    };
    let every_item = !scan.fold && !scan.needs_a_cell_per_item(&scan.body);
    rows.reduce(move |_g, input, out| scan.run(every_item, input, out))
        .map(move |(g, (item, v))| {
            let mut k = g;
            k.push((cat, item));
            k.sort_unstable();
            (k, v)
        })
}

/// Where a recurrence's groups come from.
struct Source<'a, 's> {
    scan: &'a Scan,
    colls: &'a [Coll<'s>],
    /// The group's categories.
    all: Cats,
}

impl<'s> Source<'_, 's> {
    /// The groups where `e` may have a value at the first item it has one at,
    /// over the categories it returns with them, or `None` where `e` limits
    /// them to nothing (a literal). An earlier value adds no group: its own
    /// group had a first value.
    fn of(&self, e: &Expr) -> Option<(Cats, Groups<'s>)> {
        match e {
            Expr::Literal(_) | Expr::Category(_) => None,
            Expr::Ref(m, _) => match self.scan.slot(*m) {
                Some((_, _, default)) => self.of(default.as_ref()?),
                None => self.read(self.scan.read(*m)?),
            },
            Expr::UnaryOp(_, a) => self.of(a),
            Expr::BinaryOp(_, a, b) => self.both(self.of(a), self.of(b)),
            Expr::Call(f, args) if f.0 == lazy::IF => {
                let test = self.of(&args[0]);
                let want = self.scan.dims(e) & self.all;
                if test.as_ref().map_or(0, |t| t.0) == want {
                    return test;
                }
                let sides = args[1..]
                    .iter()
                    .map(|b| self.both(test.clone(), self.of(b)));
                either(want, sides)
            }
            Expr::Call(f, args) if f.0 == lazy::COALESCE => either(
                self.scan.dims(e) & self.all,
                args.iter().map(|a| self.of(a)),
            ),
            Expr::Call(f, args) => match lazily(*f, args) {
                Some(e) => self.of(&e),
                None => args.iter().fold(None, |acc, a| self.both(acc, self.of(a))),
            },
        }
    }

    /// The groups where read `i` has a cell.
    fn read(&self, i: usize) -> Option<(Cats, Groups<'s>)> {
        let cats = self.scan.reads[i].1 & self.all;
        let keys = self.keys(cats);
        let c = self.colls[i].clone();
        (cats != 0).then(|| (cats, c.map(move |(k, _)| project(&k, &keys)).distinct()))
    }

    fn keys(&self, cats: Cats) -> Vec<u32> {
        let all = self.scan.cats.iter().copied();
        all.filter(|c| cats & self.scan.bit(*c) != 0).collect()
    }

    /// The groups in `a` and in `b`, joined on the categories they share.
    fn both(
        &self,
        a: Option<(Cats, Groups<'s>)>,
        b: Option<(Cats, Groups<'s>)>,
    ) -> Option<(Cats, Groups<'s>)> {
        let ((ac, a), (bc, b)) = match (a, b) {
            (Some(a), Some(b)) => (a, b),
            (a, b) => return a.or(b),
        };
        let (on, too) = (self.keys(ac & bc), self.keys(ac & bc));
        let joined = a
            .map(move |g| (project(&g, &on), g))
            .join(b.map(move |g| (project(&g, &too), g)))
            .map(|(_, (x, y))| union_keys(&x, &y));
        Some((ac | bc, joined))
    }
}

/// The groups in any of `sides` that ranges over all of `want`.
fn either<'s>(
    want: Cats,
    sides: impl Iterator<Item = Option<(Cats, Groups<'s>)>>,
) -> Option<(Cats, Groups<'s>)> {
    sides
        .flatten()
        .filter(|(cats, _)| *cats == want)
        .reduce(|(cats, a), (_, b)| (cats, a.concat(b).distinct()))
}
