//! Decisions: one Cedar question ([`Policies::authorize`]), and a
//! [`Session`], one principal's cached view of one model.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::str::FromStr;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use cedar_policy::{
    Authorizer, Context, Entities, Entity, EntityUid, PolicySet, Request, RestrictedExpression,
};
use improv_core_model::{
    functions, CategoryId, Coordinate, ItemId, MeasureId, MeasureKind, Model, ViewId,
};

use crate::doc::{schema, uid, Policies};
use crate::{Action, Channel, Principal, Resource, MODEL_ID};

/// One Cedar decision: allowed or not, the policies that decided it (the
/// permits that allowed it, or the forbids that denied it), and any
/// evaluation errors. An error denies, whatever the policies say: Cedar
/// skips a policy that errors, which could turn a broken forbid into an
/// allow.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub allow: bool,
    pub policies: Vec<String>,
    pub errors: Vec<String>,
}

/// One question a composite check asked, and its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    pub action: Action,
    pub resource: Resource,
    pub decision: Decision,
}

/// The schema's action entities (`ViewModel in Read`, …), built once.
fn action_entities() -> &'static [Entity] {
    static ACTIONS: OnceLock<Vec<Entity>> = OnceLock::new();
    ACTIONS.get_or_init(|| {
        let e = schema().action_entities().expect("the schema's actions");
        e.iter().cloned().collect()
    })
}

fn action_uid(a: Action) -> EntityUid {
    EntityUid::from_str(&format!("Improv::Action::{:?}", a.name())).expect("action uids parse")
}

fn model_uid() -> EntityUid {
    uid("Model", MODEL_ID)
}

fn entity(
    uid: EntityUid,
    parents: impl IntoIterator<Item = EntityUid>,
    attrs: Vec<(&str, RestrictedExpression)>,
) -> Entity {
    let attrs = attrs.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    // Only string and entity attributes, which cannot fail to evaluate.
    Entity::new(uid, attrs, parents.into_iter().collect()).expect("plain attributes")
}

/// A resource's uid, and the entities a request about it needs.
type Slice = (EntityUid, Vec<Entity>);

/// What a session needs of the model's structure: copied once, so a
/// session outlives the `Model` it was built from.
#[derive(Debug, Clone, Default)]
struct Structure {
    /// Each measure: an input?, its categories, the measures it reads.
    measures: HashMap<MeasureId, (bool, Vec<CategoryId>, Vec<MeasureId>)>,
    items: HashMap<ItemId, CategoryId>,
    categories: HashSet<CategoryId>,
    views: HashMap<ViewId, MeasureId>,
}

impl Structure {
    fn of(model: &Model) -> Structure {
        Structure {
            measures: (model.measures.iter())
                .map(|(id, m)| {
                    let reads = match &m.kind {
                        MeasureKind::Input => Vec::new(),
                        MeasureKind::Derived(f) => {
                            let mut r = f.referenced_measures();
                            // A fold's own values, not measures of the model.
                            r.retain(|m| functions::lambda_slot_of(*m).is_none());
                            r.sort_unstable();
                            r.dedup();
                            r
                        }
                    };
                    (*id, (m.is_input(), m.categories.clone(), reads))
                })
                .collect(),
            items: model
                .items
                .iter()
                .map(|(id, i)| (*id, i.category))
                .collect(),
            categories: model.categories.keys().copied().collect(),
            views: model.views.iter().map(|(id, v)| (*id, v.measure)).collect(),
        }
    }

    fn measure_entity(&self, m: MeasureId) -> Result<Entity, String> {
        let (input, _, _) = self
            .measures
            .get(&m)
            .ok_or_else(|| format!("no measure {}", m.0))?;
        let kind = if *input { "input" } else { "derived" };
        Ok(entity(
            uid("Measure", &m.0.to_string()),
            [model_uid()],
            vec![("kind", RestrictedExpression::new_string(kind.into()))],
        ))
    }

    fn category_entity(&self, c: CategoryId) -> Result<Entity, String> {
        if !self.categories.contains(&c) {
            return Err(format!("no category {}", c.0));
        }
        Ok(entity(
            uid("Category", &c.0.to_string()),
            [model_uid()],
            vec![],
        ))
    }

    /// The entity of category `c`'s item `id` (as policies name it), and the
    /// category's.
    fn item_entities(&self, id: &str, c: CategoryId) -> Result<[Entity; 2], String> {
        Ok([
            entity(uid("Item", id), [uid("Category", &c.0.to_string())], vec![]),
            self.category_entity(c)?,
        ])
    }

    /// The uid of a cell of `m` and the entities a request about it needs,
    /// from its items: each one's id and its category, in `m`'s order.
    fn cell_slice(&self, m: MeasureId, items: &[(&str, CategoryId)]) -> Result<Slice, String> {
        let measure = self.measure_entity(m)?;
        let ids: Vec<&str> = items.iter().map(|(i, _)| *i).collect();
        let cell_uid = uid("Cell", &format!("{}:{}", m.0, ids.join(",")));
        let mut parents = vec![measure.uid()];
        let mut es = vec![measure, entity(model_uid(), [], vec![])];
        for (i, c) in items {
            let [item, cat] = self.item_entities(i, *c)?;
            parents.push(item.uid());
            es.extend([item, cat]);
        }
        es.push(entity(cell_uid.clone(), parents, vec![]));
        Ok((cell_uid, es))
    }

    /// The coordinate's items, in the measure's category order, after
    /// checking it names one item of each of the measure's categories.
    fn cell_items(&self, m: MeasureId, at: &Coordinate) -> Result<Vec<ItemId>, String> {
        let (_, cats, _) = self
            .measures
            .get(&m)
            .ok_or_else(|| format!("no measure {}", m.0))?;
        let fits = at.dims.len() == cats.len()
            && cats
                .iter()
                .all(|c| at.dims.get(c).is_some_and(|i| self.items.get(i) == Some(c)));
        if !fits {
            return Err(format!(
                "the coordinate does not name one item of each category of measure {}",
                m.0
            ));
        }
        Ok(cats.iter().map(|c| at.dims[c]).collect())
    }

    /// The resource's uid and the entities a request about it needs: it,
    /// its ancestors, and what its attributes point at.
    fn slice(&self, r: &Resource) -> Result<Slice, String> {
        let model = entity(model_uid(), [], vec![]);
        Ok(match r {
            Resource::Model => (model_uid(), vec![model]),
            Resource::Category(c) => {
                let e = self.category_entity(*c)?;
                (e.uid(), vec![e, model])
            }
            Resource::Item(i) => {
                let c = (self.items.get(i)).ok_or_else(|| format!("no item {}", i.0))?;
                let [item, cat] = self.item_entities(&i.0.to_string(), *c)?;
                (item.uid(), vec![item, cat, model])
            }
            Resource::Measure(m) => {
                let e = self.measure_entity(*m)?;
                (e.uid(), vec![e, model])
            }
            Resource::View(v) => {
                let m = *self
                    .views
                    .get(v)
                    .ok_or_else(|| format!("no view {}", v.0))?;
                let measure = self.measure_entity(m)?;
                let view = entity(
                    uid("View", &v.0.to_string()),
                    [model_uid()],
                    vec![(
                        "measure",
                        RestrictedExpression::new_entity_uid(measure.uid()),
                    )],
                );
                (view.uid(), vec![view, measure, model])
            }
            Resource::Cell(m, at) => {
                let items = self.cell_items(*m, at)?;
                let ids: Vec<String> = items.iter().map(|i| i.0.to_string()).collect();
                let of = items.iter().map(|i| self.items[i]);
                let items: Vec<_> = ids.iter().map(String::as_str).zip(of).collect();
                self.cell_slice(*m, &items)?
            }
        })
    }
}

/// The principal's entity: a User whose parents are every group it is in
/// (transitively, so no Group entity is needed) and every role it has.
fn principal_entity(p: &Principal, groups: &BTreeSet<String>) -> Entity {
    let parents =
        (groups.iter().map(|g| uid("Group", g))).chain(p.roles.iter().map(|r| uid("Role", r)));
    entity(uid("User", &p.user), parents, vec![])
}

/// The policies that can apply to `principal` doing `action`: those whose
/// principal scope is any principal, `principal` itself, or one of its
/// groups or roles, and whose action scope can contain `action`. Exact: a
/// policy outside them is false for every such request, so dropping it
/// changes no decision and no reason. Cedar evaluates every policy of a
/// set, so a session asks of these alone.
fn applicable(policies: &Policies, principal: &Entity, action: Action) -> PolicySet {
    use cedar_policy::{ActionConstraint, PrincipalConstraint};
    let me = principal.uid();
    let (_, _, parents) = principal.clone().into_inner();
    let mine = |u: &EntityUid| *u == me || parents.contains(u);
    let act = action_uid(action);
    let groups = action_groups(action);
    let mut out = PolicySet::new();
    for p in policies.set.policies() {
        let principal_ok = match p.principal_constraint() {
            PrincipalConstraint::Any | PrincipalConstraint::Is(_) => true,
            PrincipalConstraint::Eq(u) => u == me,
            PrincipalConstraint::In(u) | PrincipalConstraint::IsIn(_, u) => mine(&u),
        };
        let action_ok = match p.action_constraint() {
            ActionConstraint::Any => true,
            ActionConstraint::Eq(a) => a == act,
            ActionConstraint::In(list) => list.iter().any(|a| *a == act || groups.contains(a)),
        };
        if principal_ok && action_ok {
            // Ids are unique in `policies.set`, so adding cannot fail.
            let _ = out.add(p.clone());
        }
    }
    out
}

/// The action groups `action` is in (`Read`, `Write`, `Build`).
fn action_groups(action: Action) -> Vec<EntityUid> {
    let group = |n: &str| EntityUid::from_str(&format!("Improv::Action::{n:?}")).expect("uid");
    match action {
        Action::ViewModel | Action::ReadMeasure | Action::ReadItem | Action::ReadCell => {
            vec![group("Read")]
        }
        Action::EditCell => vec![group("Write")],
        Action::DefineMeasure | Action::EditStructure | Action::ManageViews => {
            vec![group("Build")]
        }
        Action::Admin => vec![],
    }
}

/// The entities every request of `principal` shares: the schema's actions
/// and the principal.
fn base_entities(principal: &Entity) -> Entities {
    Entities::from_entities(
        action_entities().iter().cloned().chain([principal.clone()]),
        None,
    )
    .expect("actions and one user are a valid store")
}

/// Ask Cedar once: `set` holds the policies to evaluate, `base` the
/// entities from [`base_entities`].
fn ask(
    set: &PolicySet,
    base: &Entities,
    (resource, slice): Slice,
    principal: &Entity,
    channel: Channel,
    action: Action,
) -> Result<Decision, String> {
    static AUTHORIZER: OnceLock<Authorizer> = OnceLock::new();
    let context = Context::from_pairs([(
        "channel".to_string(),
        RestrictedExpression::new_string(channel.name().into()),
    )])
    .map_err(|e| e.to_string())?;
    let request = Request::new(
        principal.uid(),
        action_uid(action),
        resource,
        context,
        Some(schema()),
    )
    .map_err(|e| format!("{action} does not apply to this resource: {e}"))?;
    let entities = (base.clone())
        .add_entities(slice, None)
        .map_err(|e| e.to_string())?;
    let response = AUTHORIZER
        .get_or_init(Authorizer::new)
        .is_authorized(&request, set, &entities);
    let errors: Vec<String> = response
        .diagnostics()
        .errors()
        .map(ToString::to_string)
        .collect();
    let mut decided: Vec<String> = response
        .diagnostics()
        .reason()
        .map(ToString::to_string)
        .collect();
    decided.sort();
    Ok(Decision {
        allow: response.decision() == cedar_policy::Decision::Allow && errors.is_empty(),
        policies: decided,
        errors,
    })
}

impl Policies {
    /// Ask once, uncached, whether `principal` may do `action` on
    /// `resource` of `model`. This is the raw Cedar question; enforcement
    /// uses a [`Session`]'s composite rules, which ask several. An error
    /// when the resource is not in the model, or the action does not apply
    /// to it (ReadCell on a measure).
    pub fn authorize(
        &self,
        model: &Model,
        principal: &Principal,
        channel: Channel,
        action: Action,
        resource: &Resource,
    ) -> Result<Decision, String> {
        let me = principal_entity(principal, &self.groups().of(&principal.user));
        let base = base_entities(&me);
        let slice = Structure::of(model).slice(resource)?;
        ask(&self.set, &base, slice, &me, channel, action)
    }
}

/// The cache's key: decisions are equal within a class. A cell's decision
/// depends only on its measure and on those of its items some policy names
/// (cells have no attributes and no policy names one); an item's on its
/// category, unless a policy names it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Class {
    Model,
    Category(CategoryId),
    Item(CategoryId, Option<ItemId>),
    Measure(MeasureId),
    View(ViewId),
    Cell(MeasureId, Vec<ItemId>),
}

/// How much of a measure a principal may read: [`Session::readable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readable {
    /// No cell.
    None,
    /// At least one cell, and not all of them, as far as the first 1,024
    /// kinds of cell tell.
    Some,
    /// Every cell.
    All,
    /// None of the first 1,024 kinds of cell, and there are more.
    Unknown,
}

/// The most kinds of cell [`Session::readable`] asks Cedar about.
// shortcut: about 0.1 s for a measure with that many, all hidden (80 items
// named, release build), once per session; decide from the policies' scopes
// if models with hundreds of such measures turn up.
const MAX_KINDS: usize = 1024;

/// One category's items, for [`Session::readable`].
#[derive(Default)]
struct Kinds {
    /// The id of one readable item of each kind: each item that a policy
    /// about ReadCell names is a kind, and all others are one (`None`).
    readable: BTreeMap<Option<ItemId>, String>,
    /// Whether the category has an item the principal may not read.
    hidden: bool,
}

/// What a finding of [`Session::lint`] says a readable measure reveals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reveals {
    /// It reads this hidden measure (directly, or through hidden measures).
    Measure(MeasureId),
    /// It aggregates over this category, which has these hidden items.
    Items(CategoryId, Vec<ItemId>),
    /// Some of its own cells are hidden, and the principal may define
    /// measures: a formula that reads it is computed from those cells too.
    Cells,
}

/// One principal's view of one model under one policy version: decisions
/// cached by class, and the composite rules every enforcement point
/// applies. Build a new one when the policies or the model's structure
/// change. Without policies everything is allowed (0.12's behavior).
pub struct Session {
    policies: Option<Arc<Policies>>,
    principal: Entity,
    /// The entities every request shares (see [`base_entities`]).
    base: Entities,
    /// Per action, the policies that can apply ([`applicable`]).
    sets: Mutex<HashMap<Action, Arc<PolicySet>>>,
    channel: Channel,
    structure: Structure,
    named_items: HashSet<ItemId>,
    cache: Mutex<HashMap<(Action, Class), bool>>,
    /// [`Session::look`]'s answers.
    readable: Mutex<HashMap<(MeasureId, bool), Readable>>,
    kinds: OnceLock<HashMap<CategoryId, Kinds>>,
}

impl Session {
    /// A session for `principal` over `model`; `policies` `None` is an
    /// unrestricted model.
    pub fn new(
        policies: Option<Arc<Policies>>,
        model: &Model,
        principal: &Principal,
        channel: Channel,
    ) -> Session {
        let groups = (policies.as_ref())
            .map(|p| p.groups().of(&principal.user))
            .unwrap_or_default();
        let named_items = (policies.iter())
            .flat_map(|p| p.named.iter())
            .filter(|(ty, _)| ty == "Improv::Item")
            .filter_map(|(_, id)| id.parse().ok().map(ItemId))
            .collect();
        let me = principal_entity(principal, &groups);
        Session {
            base: base_entities(&me),
            sets: Mutex::new(HashMap::new()),
            principal: me,
            policies,
            channel,
            structure: Structure::of(model),
            named_items,
            cache: Mutex::new(HashMap::new()),
            readable: Mutex::new(HashMap::new()),
            kinds: OnceLock::new(),
        }
    }

    /// Whether the model has policies (else everything is allowed).
    pub fn restricted(&self) -> bool {
        self.policies.is_some()
    }

    /// Whether a policy names item `i`. Such an item is a decision class
    /// of its own; every other item of a category shares one, so a
    /// decision about one of them is the decision about all of them.
    pub fn item_named(&self, i: ItemId) -> bool {
        self.named_items.contains(&i)
    }

    /// Whether a policy names `r` by its id, which the model need not have:
    /// a new object given that id would get what the policy says of it.
    pub fn names(&self, r: &Resource) -> bool {
        let (ty, id) = match r {
            Resource::Measure(m) => ("Improv::Measure", m.0),
            Resource::Category(c) => ("Improv::Category", c.0),
            Resource::Item(i) => ("Improv::Item", i.0),
            Resource::View(v) => ("Improv::View", v.0),
            Resource::Model | Resource::Cell(..) => return false,
        };
        let key = (ty.to_string(), id.to_string());
        (self.policies.as_ref()).is_some_and(|p| p.named.contains(&key))
    }

    fn class(&self, r: &Resource) -> Option<Class> {
        let named = |i: &ItemId| self.named_items.contains(i);
        Some(match r {
            Resource::Model => Class::Model,
            Resource::Category(c) => Class::Category(*c),
            Resource::Item(i) => Class::Item(*self.structure.items.get(i)?, Some(*i).filter(named)),
            Resource::Measure(m) => Class::Measure(*m),
            Resource::View(v) => Class::View(*v),
            Resource::Cell(m, at) => {
                Class::Cell(*m, at.dims.values().copied().filter(named).collect())
            }
        })
    }

    /// One raw question, cached. False for a resource not in the model.
    fn decide(&self, action: Action, r: &Resource) -> bool {
        let Some(policies) = &self.policies else {
            return true;
        };
        let Some(class) = self.class(r) else {
            return false;
        };
        let key = (action, class);
        if let Some(d) = self.lock().get(&key) {
            return *d;
        }
        let allow = self.ask(policies, action, r).is_ok_and(|d| d.allow);
        self.lock().insert(key, allow);
        allow
    }

    /// Ask Cedar, uncached, of the policies that can apply to this
    /// principal and `action`.
    fn ask(&self, policies: &Policies, action: Action, r: &Resource) -> Result<Decision, String> {
        self.ask_slice(policies, action, self.structure.slice(r)?)
    }

    fn ask_slice(
        &self,
        policies: &Policies,
        action: Action,
        slice: Slice,
    ) -> Result<Decision, String> {
        let set = self.applicable(policies, action);
        ask(
            &set,
            &self.base,
            slice,
            &self.principal,
            self.channel,
            action,
        )
    }

    /// The policies that can apply to this principal and `action`.
    fn applicable(&self, policies: &Policies, action: Action) -> Arc<PolicySet> {
        let mut sets = self.sets.lock().unwrap_or_else(PoisonError::into_inner);
        let set = sets
            .entry(action)
            .or_insert_with(|| Arc::new(applicable(policies, &self.principal, action)));
        set.clone()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(Action, Class), bool>> {
        self.cache.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The questions [`Session::allowed`] asks for `action` on `resource`,
    /// in order: ViewModel first, then what the resource needs to be seen,
    /// then the action itself.
    fn steps(&self, action: Action, r: &Resource) -> Result<Vec<(Action, Resource)>, String> {
        let mut steps = vec![(Action::ViewModel, Resource::Model)];
        match (action, r) {
            (Action::ViewModel, Resource::Model) => return Ok(steps),
            (Action::ReadCell | Action::EditCell, Resource::Cell(m, at)) => {
                steps.push((Action::ReadMeasure, Resource::Measure(*m)));
                for i in self.structure.cell_items(*m, at)? {
                    steps.push((Action::ReadItem, Resource::Item(i)));
                }
                steps.push((Action::ReadCell, r.clone()));
            }
            (Action::DefineMeasure, Resource::Measure(m)) => {
                steps.push((Action::ReadMeasure, Resource::Measure(*m)));
            }
            (Action::EditStructure, Resource::Item(i)) => {
                steps.push((Action::ReadItem, Resource::Item(*i)));
            }
            (Action::ManageViews, Resource::View(v)) => {
                let m = (self.structure.views.get(v)).ok_or_else(|| format!("no view {}", v.0))?;
                steps.push((Action::ReadMeasure, Resource::Measure(*m)));
            }
            _ => {}
        }
        if !steps.iter().any(|(a, res)| *a == action && res == r) {
            steps.push((action, r.clone()));
        }
        Ok(steps)
    }

    /// Whether `principal` may do `action` on `resource`, by the composite
    /// rules: every action needs ViewModel; a cell needs its measure, each
    /// of its items and the cell readable, and EditCell an input measure;
    /// redefining a measure, renaming an item or changing a view needs it
    /// (or its measure) readable. False for a resource not in the model.
    pub fn allowed(&self, action: Action, resource: &Resource) -> bool {
        if self.policies.is_none() {
            return self.structure.exists(resource);
        }
        if action == Action::EditCell && !self.is_input(resource) {
            return false;
        }
        if let (Action::ReadCell | Action::EditCell, Resource::Cell(m, at)) = (action, resource) {
            if let Some(hit) = self.cell_cached(action, *m, at) {
                return hit;
            }
        }
        match self.steps(action, resource) {
            Ok(steps) => steps.iter().all(|(a, r)| self.decide(*a, r)),
            Err(_) => false,
        }
    }

    /// The cell rule from the cache alone, with one lock and no clones:
    /// `None` when a step is not cached yet (the slow path then asks).
    fn cell_cached(&self, action: Action, m: MeasureId, at: &Coordinate) -> Option<bool> {
        let items = self.structure.cell_items(m, at).ok()?;
        let cache = self.lock();
        let get = |a: Action, c: Class| cache.get(&(a, c)).copied();
        let mut all =
            get(Action::ViewModel, Class::Model)? && get(Action::ReadMeasure, Class::Measure(m))?;
        for i in &items {
            let named = self.named_items.contains(i).then_some(*i);
            all = all
                && get(
                    Action::ReadItem,
                    Class::Item(self.structure.items[i], named),
                )?;
        }
        let named: Vec<ItemId> = items
            .iter()
            .copied()
            .filter(|i| self.named_items.contains(i))
            .collect();
        all = all && get(Action::ReadCell, Class::Cell(m, named.clone()))?;
        if action == Action::EditCell {
            all = all && get(Action::EditCell, Class::Cell(m, named))?;
        }
        Some(all)
    }

    fn input(&self, m: MeasureId) -> bool {
        self.structure
            .measures
            .get(&m)
            .is_some_and(|(input, ..)| *input)
    }

    fn is_input(&self, r: &Resource) -> bool {
        matches!(r, Resource::Cell(m, _) if self.structure.measures.get(m).is_some_and(|(input, ..)| *input))
    }

    /// A measure's name, type and dimensions may be shown.
    pub fn measure_visible(&self, m: MeasureId) -> bool {
        self.allowed(Action::ReadMeasure, &Resource::Measure(m))
    }

    /// An item's name may be shown.
    pub fn item_visible(&self, i: ItemId) -> bool {
        self.allowed(Action::ReadItem, &Resource::Item(i))
    }

    /// A cell's value may be shown.
    pub fn cell_visible(&self, m: MeasureId, at: &Coordinate) -> bool {
        self.cell(Action::ReadCell, m, at)
    }

    /// An input cell may be set or cleared.
    pub fn cell_editable(&self, m: MeasureId, at: &Coordinate) -> bool {
        self.cell(Action::EditCell, m, at)
    }

    /// ReadCell or EditCell on a cell, as [`Session::allowed`] answers it,
    /// without building a [`Resource`]: once its classes are cached, a few
    /// hash lookups and no allocation.
    pub fn cell(&self, action: Action, m: MeasureId, at: &Coordinate) -> bool {
        if self.policies.is_some() && (action != Action::EditCell || self.input(m)) {
            if let Some(hit) = self.cell_cached(action, m, at) {
                return hit;
            }
        }
        self.allowed(action, &Resource::Cell(m, at.clone()))
    }

    /// A measure's formula may be shown: the measure and every measure the
    /// formula reads are visible.
    pub fn formula_visible(&self, m: MeasureId) -> bool {
        self.measure_visible(m)
            && (self.structure.measures.get(&m))
                .is_some_and(|(_, _, reads)| reads.iter().all(|r| self.measure_visible(*r)))
    }

    /// How much of measure `m` the principal may read, decided from one cell
    /// of each kind: cells whose items differ only in ones that no policy
    /// about ReadCell names are decided alike. A category without items
    /// counts as if it had one, so that the answer does not change when its
    /// first item comes. `None` for a measure the model lacks.
    pub fn readable(&self, m: MeasureId) -> Readable {
        self.look(m, false)
    }

    /// A formula the principal writes may read `m`: they may read at least
    /// one of its cells. A formula is computed from every cell of what it
    /// reads, so one that reads a measure with no readable cell would show
    /// them what the policies hide. False too for [`Readable::Unknown`].
    pub fn formula_may_read(&self, m: MeasureId) -> bool {
        matches!(self.look(m, true), Readable::Some | Readable::All)
    }

    /// [`Session::readable`], kept; with `any`, `Some` as soon as one readable
    /// cell is found, which most often is the first one asked about.
    fn look(&self, m: MeasureId, any: bool) -> Readable {
        let Some(policies) = &self.policies else {
            return match self.structure.measures.contains_key(&m) {
                true => Readable::All,
                false => Readable::None,
            };
        };
        let kept = || self.readable.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(r) = kept().get(&(m, any)) {
            return *r;
        }
        let r = match self.measure_visible(m) {
            true => self.look_at_kinds(policies, m, any),
            false => Readable::None,
        };
        kept().insert((m, any), r);
        r
    }

    fn look_at_kinds(&self, policies: &Policies, m: MeasureId, any: bool) -> Readable {
        let cats = &self.structure.measures[&m].1;
        let kinds = self.kinds.get_or_init(|| self.kinds(policies));
        let (mut lists, mut hidden) = (Vec::with_capacity(cats.len()), false);
        for c in cats {
            let Some(k) = kinds.get(c) else {
                return Readable::None; // the model lacks the category: no cells
            };
            lists.push(k.readable.values().collect::<Vec<_>>());
            hidden |= k.hidden;
        }
        let total = lists.iter().fold(1usize, |n, l| n.saturating_mul(l.len()));
        let mut shown = false;
        for n in 0..total.min(MAX_KINDS) {
            // The n-th combination: n's digits, one per category.
            let mut rest = n;
            let items: Vec<(&str, CategoryId)> = (lists.iter().zip(cats))
                .map(|(l, c)| {
                    let i = rest % l.len();
                    rest /= l.len();
                    (l[i].as_str(), *c)
                })
                .collect();
            let d = (self.structure.cell_slice(m, &items))
                .and_then(|s| self.ask_slice(policies, Action::ReadCell, s));
            match d.is_ok_and(|d| d.allow) {
                true => shown = true,
                false => hidden = true,
            }
            if shown && (any || hidden || total > MAX_KINDS) {
                return Readable::Some;
            }
        }
        match shown {
            true => Readable::All,
            false if total > MAX_KINDS => Readable::Unknown,
            false => Readable::None,
        }
    }

    /// Each category's [`Kinds`].
    fn kinds(&self, policies: &Policies) -> HashMap<CategoryId, Kinds> {
        let named: HashSet<String> = (self.applicable(policies, Action::ReadCell).policies())
            .flat_map(|p| p.entity_literals())
            .filter(|u| u.type_name().to_string() == "Improv::Item")
            .map(|u| u.id().unescaped().to_string())
            .collect();
        let mut of: HashMap<CategoryId, Kinds> = HashMap::new();
        let mut asked = HashSet::new();
        for (i, c) in &self.structure.items {
            // An item no policy names at all is as readable as its like.
            if !self.item_named(*i) && !asked.insert(*c) {
                continue;
            }
            let (k, id) = (of.entry(*c).or_default(), i.0.to_string());
            match self.item_visible(*i) {
                true => {
                    let kind = named.contains(&id).then_some(*i);
                    k.readable.entry(kind).or_insert(id);
                }
                false => k.hidden = true,
            }
        }
        for c in &self.structure.categories {
            of.entry(*c).or_insert_with(|| {
                // An item's id is a number, so no policy is about this one.
                let id = format!("none of {}", c.0);
                let slice = self.structure.item_entities(&id, *c).map(|[item, cat]| {
                    let model = entity(model_uid(), [], vec![]);
                    (item.uid(), vec![item, cat, model])
                });
                let d = slice.and_then(|s| self.ask_slice(policies, Action::ReadItem, s));
                let readable = d.is_ok_and(|d| d.allow);
                Kinds {
                    readable: readable.then_some((None, id)).into_iter().collect(),
                    hidden: !readable,
                }
            });
        }
        of
    }

    /// The principal could write `m`'s formula as it stands: it is visible
    /// and may read all it reads. Needed to change a LAMBDA that `m` calls,
    /// which changes what `m` shows of them.
    pub fn formula_writable(&self, m: MeasureId) -> bool {
        self.formula_visible(m)
            && (self.structure.measures[&m].2.iter()).all(|r| self.formula_may_read(*r))
    }

    /// Every question [`Session::allowed`] asks, uncached, with the
    /// policies that decided each, stopping at the first denial. For a
    /// model without policies, one allowing step that names no policy.
    pub fn explain(&self, action: Action, resource: &Resource) -> Result<Vec<Check>, String> {
        let Some(policies) = &self.policies else {
            if !self.structure.exists(resource) {
                return Err("the resource is not in the model".into());
            }
            return Ok(vec![Check {
                action,
                resource: resource.clone(),
                decision: Decision {
                    allow: true,
                    policies: Vec::new(),
                    errors: Vec::new(),
                },
            }]);
        };
        let steps = self.steps(action, resource)?;
        // As in `allowed`: a derived cell is never edited, whatever permits.
        if action == Action::EditCell && !self.is_input(resource) {
            return Ok(vec![Check {
                action,
                resource: resource.clone(),
                decision: Decision {
                    allow: false,
                    policies: Vec::new(),
                    errors: vec!["the measure is derived: its cells are computed".into()],
                },
            }]);
        }
        let mut out = Vec::new();
        for (a, r) in steps {
            let decision = self.ask(policies, a, &r)?;
            let deny = !decision.allow;
            out.push(Check {
                action: a,
                resource: r,
                decision,
            });
            if deny {
                break;
            }
        }
        Ok(out)
    }

    /// What the readable measures reveal of what is hidden. A derived one
    /// reads a hidden measure (directly, or through hidden measures it
    /// reads), or aggregates over a category with hidden items (it lacks a
    /// category an input it reads has). A total over hidden items is
    /// computed over all of them, so the visible items and the total give
    /// the hidden ones' sum. Any measure with hidden cells reveals them to a
    /// principal who may define a formula that reads it. A measure none of
    /// whose cells is readable is a hidden one here. Sorted by measure.
    pub fn lint(&self) -> Vec<(MeasureId, Reveals)> {
        let mut out = Vec::new();
        let mut ids: Vec<MeasureId> = self.structure.measures.keys().copied().collect();
        ids.sort_unstable();
        let defines = self.allowed(Action::DefineMeasure, &Resource::Model)
            || ids.iter().any(|m| {
                !self.input(*m)
                    && self.formula_visible(*m)
                    && self.allowed(Action::DefineMeasure, &Resource::Measure(*m))
            });
        for m in ids {
            let (input, cats, _) = &self.structure.measures[&m];
            if self.readable(m) == Readable::None {
                continue;
            }
            if defines && self.readable(m) == Readable::Some {
                out.push((m, Reveals::Cells));
            }
            if *input {
                continue;
            }
            let (hidden, inputs) = self.reaches(m);
            out.extend(hidden.into_iter().map(|h| (m, Reveals::Measure(h))));
            let mut over: Vec<CategoryId> = (inputs.iter())
                .flat_map(|i| self.structure.measures[i].1.iter().copied())
                .filter(|c| !cats.contains(c))
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();
            over.retain(|c| self.structure.categories.contains(c));
            for c in over {
                let mut items: Vec<ItemId> = (self.structure.items.iter())
                    .filter(|(i, cat)| **cat == c && !self.item_visible(**i))
                    .map(|(i, _)| *i)
                    .collect();
                items.sort_unstable();
                if !items.is_empty() {
                    out.push((m, Reveals::Items(c, items)));
                }
            }
        }
        out
    }

    /// From derived measure `m`: the hidden measures it reads, stopping at
    /// each visible one (whose own reads it reports itself), and every
    /// input it reads at any depth.
    fn reaches(&self, m: MeasureId) -> (BTreeSet<MeasureId>, BTreeSet<MeasureId>) {
        let (mut hidden, mut inputs, mut seen) = (BTreeSet::new(), BTreeSet::new(), HashSet::new());
        let mut todo = vec![(m, true)];
        while let Some((at, report)) = todo.pop() {
            if !seen.insert((at, report)) {
                continue;
            }
            let Some((input, _, reads)) = self.structure.measures.get(&at) else {
                continue;
            };
            if *input {
                inputs.insert(at);
            }
            for r in reads {
                let visible = self.formula_may_read(*r);
                if report && !visible {
                    hidden.insert(*r);
                }
                // Past a visible measure, its own finding covers what it reads.
                todo.push((*r, report && !visible));
            }
        }
        (hidden, inputs)
    }
}

impl Structure {
    fn exists(&self, r: &Resource) -> bool {
        match r {
            Resource::Model => true,
            Resource::Category(c) => self.categories.contains(c),
            Resource::Item(i) => self.items.contains_key(i),
            Resource::Measure(m) => self.measures.contains_key(m),
            Resource::View(v) => self.views.contains_key(v),
            Resource::Cell(m, at) => self.cell_items(*m, at).is_ok(),
        }
    }
}
