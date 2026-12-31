//! What every tabular import does, whatever the format
//! (`improv_storage_csv`, `improv_storage_sql`): an [`Importer`] checks the
//! target measure, turns rows into cells, and writes both into the model.
//!
//! The rule is the same for all of them:
//! - a new measure needs an id and a name nothing else has; importing again
//!   under the same id *and* name replaces that measure's cells;
//! - a formula measure is never a target;
//! - each row is one cell, so a second row for a coordinate is an error,
//!   as is a number that is not finite;
//! - nothing changes in the model until every row has passed.
//!
//! The backends keep their own column mappings (`ImportSpec`): SQL's names a
//! result column and a refresh policy, CSV's a header or an index and a
//! value type. There is no `DataSource` trait, since nothing calls the two
//! generically.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
// The attribute is only used inside #[cfg(test)] modules, so non-test
// coverage builds would otherwise warn that the feature is unused.
#![cfg_attr(coverage_nightly, allow(unused_features))]

use improv_core_model::{
    CategoryId, Coordinate, Item, ItemId, Measure, MeasureId, MeasureKind, Model, Name, Value,
    ValueType,
};
use std::collections::{hash_map::Entry, HashMap, HashSet};

/// The measure an import fills.
pub struct Target<'a> {
    pub measure: MeasureId,
    pub name: &'a str,
    pub value_type: ValueType,
    /// The category of each key column, made when the model lacks it.
    pub categories: Vec<(CategoryId, &'a str)>,
    /// Base id for new items (see [`ItemInterner::seeded_from`]).
    pub item_id_base: u32,
    /// Where the rows come from ("CSV: sales.csv"), for the description.
    pub source: String,
}

/// How an import's own description of a measure starts. One a person wrote
/// is kept when the measure is imported again.
const IMPORTED: &str = "imported from ";

/// One import: [`Importer::new`] checks the target, [`Importer::row`] takes
/// each row, [`Importer::commit`] writes the result. Until then the model is
/// only read, so a failed import leaves it as it was.
pub struct Importer<'a> {
    target: Target<'a>,
    interner: ItemInterner,
    cells: HashMap<(MeasureId, Coordinate), Value>,
}

impl<'a> Importer<'a> {
    /// Start an import into `model`, or say why `target` cannot be one.
    pub fn new(model: &Model, target: Target<'a>) -> Result<Self, String> {
        check_target(model, &target)?;
        Ok(Importer {
            interner: ItemInterner::seeded_from(model, target.item_id_base),
            cells: HashMap::new(),
            target,
        })
    }

    /// Take one row: an item name for each of the target's categories, and
    /// the cell's value. The caller says which row an error is about.
    pub fn row<'n>(
        &mut self,
        names: impl Iterator<Item = &'n str> + Clone,
        value: Value,
    ) -> Result<(), String> {
        if let Value::Number(n) = value {
            if !n.is_finite() {
                return Err(format!("{n} is not a number a cell can hold"));
            }
        }
        let categories = &self.target.categories;
        let coord = Coordinate::from_pairs(
            categories
                .iter()
                .zip(names.clone())
                .map(|((cat, _), name)| (*cat, self.interner.intern(*cat, name))),
        );
        match self.cells.entry((self.target.measure, coord)) {
            Entry::Vacant(cell) => {
                cell.insert(value);
                Ok(())
            }
            Entry::Occupied(_) => {
                let at: Vec<String> = categories
                    .iter()
                    .zip(names)
                    .map(|((_, cat), name)| format!("{cat}={name}"))
                    .collect();
                Err(format!(
                    "a second value for {}: an import takes one row for each cell, so total \
                     such rows first",
                    at.join(",")
                ))
            }
        }
    }

    /// How many cells the rows so far make.
    pub fn len(&self) -> usize {
        self.cells.len()
    }

    /// Whether no row has been taken.
    pub fn is_empty(&self) -> bool {
        self.cells.is_empty()
    }

    /// Write the categories, items, measure and cells into `model` (the one
    /// [`Importer::new`] saw) and return the number of cells. A measure
    /// imported before loses all its old cells, and keeps its number format
    /// and a description a person wrote.
    pub fn commit(self, model: &mut Model) -> usize {
        let t = self.target;
        for (id, name) in &t.categories {
            if !model.categories.contains_key(id) {
                model.add_category(*id, *name);
            }
        }
        self.interner.register(model);

        let note = format!("{IMPORTED}{}", t.source);
        let (description, format) = match model.measures.get(&t.measure) {
            None => (Some(note), None),
            Some(m) => {
                let kept = m.description.clone();
                let description = kept.map(|d| if d.starts_with(IMPORTED) { note } else { d });
                (description, m.format)
            }
        };
        model.add_measure(Measure {
            id: t.measure,
            name: Name(t.name.to_string()),
            value_type: t.value_type,
            categories: t.categories.iter().map(|(id, _)| *id).collect(),
            kind: MeasureKind::Input,
            description,
            format,
        });
        model.inputs.retain(|(m, _), _| *m != t.measure);
        let count = self.cells.len();
        model.inputs.extend(self.cells);
        count
    }
}

/// Refuse a target that would replace or shadow something: a formula, an id
/// that is another measure's or category's, or a name already in use
/// (formulas refer to measures, categories and LAMBDAs by name). A measure
/// or category that exists under the same id and name is itself.
fn check_target(model: &Model, target: &Target) -> Result<(), String> {
    let free = |name: &str| {
        let holder = if let Some(m) = model.measure_by_name(name) {
            format!("measure {}", m.id.0)
        } else if let Some(c) = model.category_by_name(name) {
            format!("category {}", c.id.0)
        } else if model.lambda_by_name(name).is_some() {
            "a LAMBDA".to_string()
        } else {
            return Ok(());
        };
        Err(format!("the name {name:?} is taken by {holder}"))
    };
    let (id, name) = (target.measure, target.name);
    match model.measures.get(&id) {
        None => free(name)?,
        Some(m) if m.name.0 != name => {
            return Err(format!(
                "measure id {} is in use by {}; pick another id",
                id.0, m.name.0
            ))
        }
        Some(m) if m.is_derived() => {
            return Err(format!(
                "measure {} {name} is computed by its formula; import into a new measure",
                id.0
            ))
        }
        Some(_) => {}
    }
    for (cat, name) in &target.categories {
        match model.categories.get(cat) {
            None if *name == target.name => {
                return Err(format!(
                    "the measure and a category cannot both be named {name:?}"
                ))
            }
            None => free(name)?,
            Some(c) if c.name.0 != *name => {
                return Err(format!(
                    "category id {} is {}, not {name}; give its name, or another id",
                    cat.0, c.name.0
                ))
            }
            Some(_) => {}
        }
    }
    Ok(())
}

/// Per-category `name -> ItemId` interner used while importing rows: dimension
/// values are looked up (reusing an existing item of that name) or minted a
/// fresh sequential id. Seed from the model's current items so re-import /
/// refresh reuses items instead of creating duplicates with the same name.
#[derive(Debug, Default)]
pub struct ItemInterner {
    next_item: u32,
    map: HashMap<CategoryId, HashMap<String, ItemId>>,
}

impl ItemInterner {
    /// Seed the interner from `model`'s existing items. Minted ids start at
    /// `item_id_base`, but never below `max(existing item id) + 1`: on a repeat
    /// import the caller passes the same fixed base (the GUI wizard always
    /// passes 1_000_000), so allocating straight from the base would re-mint an
    /// id a *differently named* item already owns — `register` then keeps the
    /// old name and the new row's value silently lands under the wrong label.
    /// Allocating above the model's maximum guarantees freshness while the base
    /// still acts as the floor for a fresh import.
    pub fn seeded_from(model: &Model, item_id_base: u32) -> Self {
        let mut map: HashMap<CategoryId, HashMap<String, ItemId>> = HashMap::new();
        let mut max_id = 0u32;
        for it in model.items.values() {
            map.entry(it.category)
                .or_default()
                .insert(it.name.0.clone(), it.id);
            max_id = max_id.max(it.id.0);
        }
        Self {
            next_item: item_id_base.max(max_id.saturating_add(1)),
            map,
        }
    }

    /// Look up (or mint) the item id for `name` under `category`.
    pub fn intern(&mut self, category: CategoryId, name: &str) -> ItemId {
        if let Some(id) = self.map.entry(category).or_default().get(name) {
            return *id;
        }
        let id = ItemId(self.next_item);
        self.next_item += 1;
        self.map
            .get_mut(&category)
            .expect("just inserted by or_default above")
            .insert(name.to_string(), id);
        id
    }

    /// Register every interned item into `model`'s `items`/`categories` maps,
    /// each category listing its items by id: the order they were first seen,
    /// and the order every store loads them in. Call once, after all rows are
    /// interned.
    pub fn register(&self, model: &mut Model) {
        for (cat, items) in &self.map {
            // The category's list as a set, built once: a `Vec::contains`
            // per item made a wide category O(n²).
            let mut listed: HashSet<ItemId> = model
                .categories
                .get(cat)
                .map(|c| c.items.iter().copied().collect())
                .unwrap_or_default();
            for (name, id) in items {
                model.items.entry(*id).or_insert_with(|| Item {
                    id: *id,
                    category: *cat,
                    name: Name(name.clone()),
                });
                if let Some(c) = model.categories.get_mut(cat) {
                    if listed.insert(*id) {
                        c.items.push(*id);
                    }
                }
            }
            // `items` is a hash map; PREV and LAST walk the listed order.
            if let Some(c) = model.categories.get_mut(cat) {
                c.items.sort_unstable();
            }
        }
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;
    use improv_core_model::{Expr, Formula, NamedLambda, NumberFormat};

    #[test]
    fn register_lists_each_item_once_and_skips_unknown_categories() {
        let mut model = Model::new();
        let (cat, gone) = (CategoryId(1), CategoryId(9));
        model.add_category(cat, "Time");
        model.items.insert(
            ItemId(1),
            Item {
                id: ItemId(1),
                category: cat,
                name: Name("2025".into()),
            },
        );
        model
            .categories
            .get_mut(&cat)
            .unwrap()
            .items
            .push(ItemId(1));
        let mut interner = ItemInterner::seeded_from(&model, 10);
        interner.intern(cat, "2025");
        let (a, b) = (interner.intern(cat, "2026"), interner.intern(cat, "2027"));
        let orphan = interner.intern(gone, "x");
        interner.register(&mut model);
        interner.register(&mut model); // a second register adds nothing
        assert_eq!(model.categories[&cat].items, [ItemId(1), a, b]);
        // No category: the item is recorded, no category appears.
        assert_eq!(model.items[&orphan].category, gone);
        assert!(!model.categories.contains_key(&gone));
    }

    #[test]
    fn register_lists_new_items_in_the_order_they_were_seen() {
        let mut model = Model::new();
        model.add_category(CategoryId(1), "Day");
        let mut interner = ItemInterner::seeded_from(&model, 1);
        let ids: Vec<ItemId> = (0..200)
            .map(|i| interner.intern(CategoryId(1), &format!("d{i}")))
            .collect();
        interner.register(&mut model);
        assert_eq!(model.categories[&CategoryId(1)].items, ids);
    }

    #[test]
    fn interner_reuses_existing_items_by_name_and_mints_new_ones() {
        let mut model = Model::new();
        let cat = CategoryId(1);
        model.add_category(cat, "Time");
        model.items.insert(
            ItemId(1),
            Item {
                id: ItemId(1),
                category: cat,
                name: Name("2025".into()),
            },
        );

        let mut interner = ItemInterner::seeded_from(&model, 1000);
        let existing = interner.intern(cat, "2025");
        assert_eq!(existing, ItemId(1), "reuses the pre-existing item");
        let fresh1 = interner.intern(cat, "2026");
        let fresh2 = interner.intern(cat, "2026");
        assert_eq!(fresh1, fresh2, "same name interns to the same id");
        assert_ne!(fresh1, ItemId(1));

        interner.register(&mut model);
        assert_eq!(model.categories.get(&cat).unwrap().items.len(), 2);
        assert!(model.items.contains_key(&fresh1));
    }

    #[test]
    fn mints_above_existing_ids_even_when_base_is_lower() {
        // A prior import left item 1_000_000 ⇒ re-seeding with the same fixed
        // base must not hand that id to a different name.
        let mut model = Model::new();
        let cat = CategoryId(1);
        model.add_category(cat, "Time");
        model.items.insert(
            ItemId(1_000_000),
            Item {
                id: ItemId(1_000_000),
                category: cat,
                name: Name("2025".into()),
            },
        );

        let mut interner = ItemInterner::seeded_from(&model, 1_000_000);
        let fresh = interner.intern(cat, "2026");
        assert_ne!(fresh, ItemId(1_000_000));
        interner.register(&mut model);
        assert_eq!(model.items.get(&ItemId(1_000_000)).unwrap().name.0, "2025");
        assert_eq!(model.items.get(&fresh).unwrap().name.0, "2026");
    }

    fn target(id: u32, name: &'static str, categories: &[(u32, &'static str)]) -> Target<'static> {
        Target {
            measure: MeasureId(id),
            name,
            value_type: ValueType::Number,
            categories: categories
                .iter()
                .map(|(c, n)| (CategoryId(*c), *n))
                .collect(),
            item_id_base: 100,
            source: "CSV: f.csv".into(),
        }
    }

    /// Import `rows` (item names, value) whole, or not at all.
    fn import(
        model: &mut Model,
        target: Target,
        rows: &[(&[&'static str], f64)],
    ) -> Result<usize, String> {
        let mut import = Importer::new(model, target)?;
        assert!(import.is_empty());
        for (names, v) in rows {
            import.row(names.iter().copied(), Value::Number(*v))?;
        }
        assert_eq!(import.len(), rows.len());
        Ok(import.commit(model))
    }

    /// The cells of measure `id`, by item names.
    fn cells(model: &Model, id: u32) -> Vec<(String, Value)> {
        let mut out: Vec<_> = (model.inputs.iter())
            .filter(|((m, _), _)| *m == MeasureId(id))
            .map(|((_, at), v)| {
                let names: Vec<&str> = at.dims.values().map(|i| &*model.items[i].name.0).collect();
                (names.join("/"), v.clone())
            })
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    #[test]
    fn a_second_row_for_a_cell_and_a_nan_are_refused() {
        let mut m = Model::new();
        let dims = [(1, "Time"), (2, "Product")];
        let rows: [(&[&str], f64); 3] = [
            (&["Jan", "A"], 1.0),
            (&["Jan", "B"], 2.0),
            (&["Jan", "A"], 3.0),
        ];
        let e = import(&mut m, target(100, "Sales", &dims), &rows).unwrap_err();
        assert!(e.contains("a second value for Time=Jan,Product=A"), "{e}");
        for bad in [f64::NAN, f64::INFINITY] {
            let e = import(&mut m, target(100, "Sales", &dims), &[(&["Jan", "A"], bad)]);
            assert!(e.unwrap_err().contains("not a number a cell can hold"));
        }
        assert_eq!(m, Model::new(), "a refused import changes nothing");
    }

    #[test]
    fn importing_again_replaces_the_cells_and_keeps_the_format() {
        let mut m = Model::new();
        let both = [(1, "Time"), (2, "Product")];
        import(
            &mut m,
            target(100, "Sales", &both),
            &[(&["Jan", "A"], 10.0), (&["Jan", "B"], 20.0)],
        )
        .unwrap();
        let sales = |m: &Model| m.measures[&MeasureId(100)].clone();
        assert_eq!(
            sales(&m).description.as_deref(),
            Some("imported from CSV: f.csv")
        );
        let format = Some(NumberFormat {
            decimals: Some(2),
            grouping: true,
        });
        m.measures.get_mut(&MeasureId(100)).unwrap().format = format;

        // A row that is gone is gone, and the note follows the file.
        let mut again = target(100, "Sales", &both);
        again.source = "CSV: g.csv".into();
        import(&mut m, again, &[(&["Jan", "B"], 21.0)]).unwrap();
        assert_eq!(cells(&m, 100), [("Jan/B".to_string(), Value::Number(21.0))]);
        assert_eq!(
            sales(&m).description.as_deref(),
            Some("imported from CSV: g.csv")
        );

        // Over fewer categories: no cell of the old shape is left.
        m.measures.get_mut(&MeasureId(100)).unwrap().description = Some("Net".into());
        import(&mut m, target(100, "Sales", &both[..1]), &[(&["Jan"], 1.0)]).unwrap();
        assert_eq!(cells(&m, 100), [("Jan".to_string(), Value::Number(1.0))]);
        assert_eq!(sales(&m).categories, [CategoryId(1)]);
        assert_eq!(sales(&m).description.as_deref(), Some("Net"));
        assert_eq!(sales(&m).format, format);

        // A model that already has a measure and a category of one name can
        // still be imported into: nothing new takes the name.
        m.categories.get_mut(&CategoryId(1)).unwrap().name = Name("Sales".into());
        import(
            &mut m,
            target(100, "Sales", &[(1, "Sales")]),
            &[(&["Jan"], 2.0)],
        )
        .unwrap();
        assert_eq!(cells(&m, 100), [("Jan".to_string(), Value::Number(2.0))]);
    }

    #[test]
    fn an_import_takes_no_id_or_name_that_is_in_use() {
        let mut m = Model::new();
        import(
            &mut m,
            target(100, "Price", &[(1, "Time")]),
            &[(&["Jan"], 1.0)],
        )
        .unwrap();
        let mut revenue = m.measures[&MeasureId(100)].clone();
        (revenue.id, revenue.name) = (MeasureId(101), Name("Revenue".into()));
        revenue.kind = MeasureKind::Derived(Formula::new(Expr::Literal(Value::Number(2.0))));
        m.add_measure(revenue);
        let half = NamedLambda {
            name: "Half".into(),
            params: vec![],
            body: Expr::Literal(Value::Number(0.5)),
        };
        m.lambdas.insert(1, half);
        let before = m.clone();
        for (t, want) in [
            (
                target(101, "Revenue", &[(1, "Time")]),
                "computed by its formula",
            ),
            (
                target(101, "Sales", &[(1, "Time")]),
                "id 101 is in use by Revenue",
            ),
            (
                target(100, "Sales", &[(1, "Time")]),
                "id 100 is in use by Price",
            ),
            (
                target(200, "Price", &[(1, "Time")]),
                "\"Price\" is taken by measure 100",
            ),
            (
                target(200, "Time", &[(1, "Time")]),
                "\"Time\" is taken by category 1",
            ),
            (
                target(200, "Half", &[(1, "Time")]),
                "\"Half\" is taken by a LAMBDA",
            ),
            (
                target(200, "Sales", &[(1, "Region")]),
                "category id 1 is Time, not Region",
            ),
            (
                target(200, "Sales", &[(2, "Time")]),
                "\"Time\" is taken by category 1",
            ),
            (
                target(200, "Sales", &[(2, "Price")]),
                "\"Price\" is taken by measure 100",
            ),
            (
                target(200, "Sales", &[(2, "Sales")]),
                "cannot both be named \"Sales\"",
            ),
        ] {
            let e = import(&mut m, t, &[(&["Jan"], 1.0)]).unwrap_err();
            assert!(e.contains(want), "{e}");
        }
        assert_eq!(m, before);
    }

    #[test]
    fn register_skips_known_items_and_unknown_categories() {
        let mut model = Model::new();
        model.add_category(CategoryId(1), "Time");
        model.add_item(ItemId(5), CategoryId(1), "2025");
        let mut interner = ItemInterner::seeded_from(&model, 100);
        // Seeded: re-interning "2025" reuses id 5, already on the category.
        assert_eq!(interner.intern(CategoryId(1), "2025"), ItemId(5));
        let orphan = interner.intern(CategoryId(9), "x");
        interner.register(&mut model);
        assert_eq!(model.categories[&CategoryId(1)].items, [ItemId(5)]);
        // An item for a category the model lacks is stored, attached to nothing.
        assert_eq!(model.items[&orphan].category, CategoryId(9));
        assert!(!model.categories.contains_key(&CategoryId(9)));
    }
}
