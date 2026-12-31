//! The operator plan: a lowered, dimension-explicit representation of a formula
//! that maps directly onto differential-dataflow operators.
//!
//! Produced by the compiler's second phase (`compiler::build_plan`) and
//! consumed by the dataflow builder (`dataflow::build_collection`).

use crate::typed::{Dim, TypeInfo};
use improv_core_model::{BinaryOp, CategoryId, FuncId, ItemId, MeasureId, UnaryOp, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum PlanNodeKind {
    /// The base collection for an input measure.
    InputMeasure(MeasureId),
    /// A constant, broadcast over the target dimension.
    Literal(Value),
    MapUnary(UnaryOp, Box<PlanNode>),
    /// Element-wise binary op. Operands are assumed dimension-aligned (the
    /// compiler inserts `Join` nodes to align them first).
    MapBinary(BinaryOp, Box<PlanNode>, Box<PlanNode>),
    /// Align two collections on shared categories (broadcast the smaller over
    /// the larger). Result dimension is the union.
    Join {
        left: Box<PlanNode>,
        right: Box<PlanNode>,
        /// Categories both sides are joined on.
        join_keys: Vec<CategoryId>,
    },
    /// Reduce `inputs` (aligned on their full coordinate; `pred` filters
    /// them) down to `group_by`. `params` broadcast one value per group.
    /// Rows reach the reduction in item order along `order` (the reduced
    /// categories). With a `window` (one category, kept), one result per
    /// item, each over its window; a [`improv_core_model::functions::Kind::PerItem`]
    /// function also keeps the category.
    Aggregate {
        inputs: Vec<PlanNode>,
        params: Vec<PlanNode>,
        pred: Option<Box<PlanNode>>,
        group_by: Vec<CategoryId>,
        func: FuncId,
        order: Vec<(CategoryId, Vec<ItemId>)>,
        window: Option<crate::typed::Window>,
        per_item: bool,
        /// An array function's landing categories and their items: results
        /// fill them row-major (the last category varies fastest); results
        /// past the last cell are dropped. Empty: not a list.
        into: Vec<(CategoryId, Vec<ItemId>)>,
        /// Reduce flat over a category of any size: set where its groups are
        /// sparse (the engine decides, at build time), so blocks would hold
        /// a row or two each. Never set for `PRODUCT` and `SUMSQ`, whose
        /// blocked rounding differs.
        flat: bool,
        /// Several rows may share an item: a `[…]` list leaves out a category
        /// of what is reduced. A per-item function then gives a cell several
        /// values.
        ties: bool,
    },
    /// A static per-item collection of a category: one cell per item.
    Items(CategoryId, Vec<(ItemId, Value)>),
    /// A recurrence along `cat`: per group of the other categories, items in
    /// `order`, each cell is `body` evaluated (by the scalar evaluator) with
    /// `refs` at its coordinate and each slot's placeholder bound to this
    /// measure's own value `back` items earlier (or the slot's default). With
    /// `fold`, items without a cell of the first of `refs` are passed over,
    /// and "earlier" is the last value there is, however far back.
    Recurrence {
        body: improv_core_model::Expr,
        refs: Vec<(MeasureId, PlanNode)>,
        slots: Vec<(MeasureId, i64, Option<improv_core_model::Expr>)>,
        cat: CategoryId,
        order: Vec<ItemId>,
        fold: bool,
    },
    /// An outer union: at each coordinate of the domain, the first of `args`
    /// with a cell there. The domain is every item combination of `grid`
    /// (`FILL`), else the cells of the arguments whose dimension is the
    /// result's. An argument over fewer categories broadcasts onto the
    /// domain; it never adds coordinates of its own.
    Coalesce {
        args: Vec<PlanNode>,
        grid: Option<Vec<(CategoryId, Vec<ItemId>)>>,
    },
    /// `input` with its categories renamed (`RELABEL`, `SWAP`): per
    /// `(from, to, items)`, a cell's `from` item becomes `to`'s item it maps
    /// to; a cell whose item has no mapping is dropped. The maps apply at
    /// once, so two maps exchange two categories.
    Remap {
        input: Box<PlanNode>,
        maps: Remaps,
    },
    /// `input` moved `offset` items along `cat` (in `order`); where no cell
    /// lands, `default` (when given) at the input's own coordinates.
    Shift {
        input: Box<PlanNode>,
        cat: CategoryId,
        offset: i64,
        order: Vec<ItemId>,
        default: Option<Box<PlanNode>>,
    },
    /// A (non-aggregating) function call over its argument plans.
    FuncCall {
        func: FuncId,
        args: Vec<PlanNode>,
    },
    /// `FIXPOINT(init, LAMBDA(r, body), max_iter, tolerance)`, a measure's
    /// whole formula: `init` and `body` as written (the body reads r as
    /// `functions::lambda_slot(0, 0)`). Not a dataflow operator: the engine
    /// (`session::Engine`) solves it host-side, round by round.
    Fixpoint {
        init: improv_core_model::Expr,
        body: improv_core_model::Expr,
        max_iter: u32,
        tolerance: f64,
    },
    /// `IF(test, then, [otherwise])`, evaluated lazily: a cell where the test
    /// is true and `then` has one, where it is false and `otherwise` has one,
    /// and the test's error where it is an error. Where the test lacks some
    /// of the result's categories, each branch that has the rest
    /// ([`completes`]) supplies its own coordinates in them; a branch that
    /// has not (a literal) lands on the other branch's.
    If {
        test: Box<PlanNode>,
        then: Box<PlanNode>,
        otherwise: Option<Box<PlanNode>>,
    },
}

/// Whether an `IF`'s `branch` ranges over every category of the result
/// (`dim`) that its test (over `test`) lacks. The compiler accepts an `IF`
/// only if its test has them all or one of its branches does this.
pub(crate) fn completes(test: &Dim, branch: &Dim, dim: &Dim) -> bool {
    test.union(branch) == *dim
}

/// Category renames: `(from, to, [(from item, to item)])`.
pub type Remaps = Vec<(CategoryId, CategoryId, Vec<(ItemId, ItemId)>)>;

#[derive(Debug, Clone, PartialEq)]
pub struct PlanNode {
    pub kind: PlanNodeKind,
    pub ty: TypeInfo,
}
