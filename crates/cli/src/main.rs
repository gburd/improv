//! The `improv` command line.
//!
//! A thin front-end over `improv_store::Store` (a Mentat file, a
//! `postgres://…?model=` Postgres model, or a `duckdb:FILE?model=` model
//! in a DuckDB file). Each subcommand
//! opens the store, mutates the loaded `Model`, and saves it back.
//!
//! Coordinates (`--at`) resolve category *names* and item *names* to ids via
//! the loaded model, e.g. `--at Time=2025,Product=WidgetA`. The arguments
//! are declared in [`args`], which `--help` and the man pages come from.
#![cfg_attr(coverage_nightly, feature(coverage_attribute))]
// The attribute is only used inside #[cfg(test)] modules, so non-test
// coverage builds would otherwise warn that the feature is unused.
#![cfg_attr(coverage_nightly, allow(unused_features))]

use improv_core_model::{
    parser, parser::Definition, CategoryId, Coordinate, ExternalCall, ItemId, MatrixPlacement,
    Measure, MeasureId, MeasureKind, Model, Name, RefreshPolicy, Scenario, ScenarioId, Value,
    ValueType, View, ViewId,
};
use improv_storage_sql::{
    add_sql_measure, export_measure, refresh_sql_measure, DimensionMapping, ImportSpec,
};
use improv_store::{ChangeSet, Store};
use std::collections::HashMap;

// Declarations only (the clap derives); the value parsers below are tested.
#[cfg_attr(coverage_nightly, coverage(off))]
mod args;
// The man pages and completions, generated in tests.
#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod man;
mod policy;
mod stream;

use args::{Cli, Cmd};
use clap::{CommandFactory, Parser};

/// The CLI's own stack: clap builds the whole command tree on the stack of
/// the thread that parses (`Cli::try_parse`), and with `improv policy` that
/// passed Windows' 1 MiB main thread in a debug build (every command
/// overflowed, `--version` included). 8 MiB is Linux's default main stack.
const CLI_STACK: usize = 8 << 20;

fn main() {
    let cli = std::thread::Builder::new()
        .name("improv".into())
        .stack_size(CLI_STACK)
        .spawn(cli_main)
        .expect("start the CLI thread");
    // `cli_main` exits the process itself on every error; a panic there has
    // already printed its message (and the broken-pipe hook exits 141).
    if cli.join().is_err() {
        std::process::exit(101);
    }
}

fn cli_main() {
    quiet_broken_pipe();
    let cli = Cli::try_parse().unwrap_or_else(|e| exit_usage(e));
    if let Err(e) = run(cli) {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// `improv list m.db | head` closes our stdout early: `println!` then
/// panics with "failed printing to stdout: Broken pipe". That is the reader
/// being done, not an error: exit quietly with 141 (128 + SIGPIPE), as a
/// shell tool killed by SIGPIPE would. Every other panic keeps its message.
fn quiet_broken_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let msg = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or("");
        if msg.contains("failed printing to stdout") && msg.contains("Broken pipe") {
            std::process::exit(141);
        }
        default(info);
    }));
}

/// Exit for a parse error: `--help`/`--version` print and exit 0; a usage
/// error prints the reason, in the words the hand parser used, and exits 2.
fn exit_usage(e: clap::Error) -> ! {
    use clap::error::ErrorKind;
    match e.kind() {
        ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => e.exit(),
        _ => {
            eprintln!("error: {}", usage_message(&e));
            if let Some(clap::error::ContextValue::StyledStr(u)) =
                e.get(clap::error::ContextKind::Usage)
            {
                eprintln!("\n{u}");
            }
            eprintln!("\nFor more information, try '--help'.");
            std::process::exit(2);
        }
    }
}

/// A clap error as one line, in the hand parser's words where tests and
/// docs quote them.
fn usage_message(e: &clap::Error) -> String {
    use clap::error::{ContextKind, ContextValue, ErrorKind};
    let ctx = |k| match e.get(k) {
        Some(ContextValue::String(s)) => vec![s.clone()],
        Some(ContextValue::Strings(v)) => v.clone(),
        _ => Vec::new(),
    };
    let arg = ctx(ContextKind::InvalidArg).join(" ");
    let first_line = || {
        let text = e.render().to_string();
        let line = text.lines().next().unwrap_or_default();
        line.trim_start_matches("error: ").to_string()
    };
    match e.kind() {
        ErrorKind::InvalidSubcommand => format!(
            "unknown command '{}'",
            ctx(ContextKind::InvalidSubcommand).join(" ")
        ),
        ErrorKind::MissingRequiredArgument => ctx(ContextKind::InvalidArg)
            .iter()
            .map(|a| match a.trim_end_matches("...") {
                "<dim-col:cat-id:cat-name>" => "at least one dimension mapping is required".into(),
                "<target-measure>" => "stream needs at least one target measure".into(),
                a => format!("missing argument {a}"),
            })
            .collect::<Vec<_>>()
            .join("; "),
        // A flag without its value: `--tick` rather than `--tick 5`.
        ErrorKind::InvalidValue if ctx(ContextKind::InvalidValue).concat().is_empty() => {
            match arg.split(' ').next().unwrap_or_default() {
                "--at" => "--at needs an argument, e.g. Time=2025".into(),
                "--scenario" => "--scenario needs a name".into(),
                "--tick" => "--tick needs a value in seconds".into(),
                flag => format!("{flag} needs a value"),
            }
        }
        // Our value parsers' own message, as the hand parser printed it.
        ErrorKind::ValueValidation => {
            std::error::Error::source(e).map_or_else(first_line, |why| why.to_string())
        }
        ErrorKind::UnknownArgument => format!("unexpected argument '{arg}'"),
        _ => first_line(),
    }
}

fn run(cli: Cli) -> Result<(), String> {
    let Some(cmd) = cli.command else {
        // No command: print the help, as `improv help` does.
        Cli::command()
            .print_long_help()
            .map_err(|e| e.to_string())?;
        return Ok(());
    };
    match cmd {
        Cmd::Init { db } => cmd_init(&db),
        Cmd::AddCategory { db, id, name } => cmd_add_category(&db, id, &name),
        Cmd::AddItem {
            db,
            id,
            category,
            name,
        } => cmd_add_item(&db, id, category, &name),
        Cmd::AddMeasure {
            db,
            id,
            name,
            value_type,
            kind,
            categories,
        } => cmd_add_measure(&db, id, &name, value_type, &kind, &categories),
        Cmd::AddDerived {
            db,
            id,
            name,
            formula,
        } => cmd_add_derived(&db, id, &name, &formula),
        Cmd::Scenario {
            db,
            scenario,
            measure,
            value,
            at,
            stray,
        } => cmd_scenario(&db, &scenario, &measure, &value, &coordinate(&at, &stray)?),
        Cmd::Define {
            db,
            id,
            definition,
            refresh,
        } => cmd_define(&db, id, &definition, refresh),
        Cmd::RegisterExt {
            db,
            name,
            arity,
            body,
        } => cmd_register_ext(&db, &name, arity, &body),
        Cmd::RefreshExt { db, measure } => cmd_refresh_ext(&db, &measure),
        Cmd::Set {
            db,
            measure,
            value,
            at,
            stray,
        } => cmd_set(&db, &measure, &value, &coordinate(&at, &stray)?),
        Cmd::List { db } => cmd_list(&db),
        Cmd::SaveView {
            db,
            id,
            name,
            measure,
            rows,
            cols,
        } => cmd_save_view(&db, id, &name, &measure, rows.as_deref(), cols.as_deref()),
        Cmd::Format {
            db,
            measure,
            format,
        } => cmd_format(&db, &measure, &format.join(" ")),
        Cmd::Show { db, measure } => cmd_show(&db, &measure),
        Cmd::Eval {
            db,
            measure,
            scenario,
        } => cmd_eval(&db, &measure, scenario.as_deref()),
        Cmd::Export { db } => cmd_export(&db),
        Cmd::ImportSql(a) => cmd_import_sql(a),
        Cmd::RefreshSql {
            db,
            source,
            measure,
        } => cmd_refresh_sql(&db, &source, &measure),
        Cmd::RefreshAll { db, source } => cmd_refresh_all(&db, source.as_deref()),
        Cmd::ServeRefresh { db, source, tick } => cmd_serve_refresh(&db, source.as_deref(), tick),
        Cmd::ExportSql {
            db,
            target,
            measure,
            table,
            value_col,
        } => cmd_export_sql(&db, &target, &measure, &table, &value_col),
        Cmd::ImportCsv(a) => cmd_import_csv(a),
        Cmd::ExportCsv {
            db,
            target,
            measure,
            tsv,
        } => cmd_export_csv(&db, &target, &measure, tsv),
        Cmd::Stream { db, targets } => stream::run(&db, &targets),
        Cmd::Policy(p) => policy::run(p),
    }
}

/// The `--at` pairs of `set`/`scenario`, as the hand parser saw them: a
/// token clap left over (`stray`) is the `--at` the user forgot.
fn coordinate(at: &[String], stray: &[String]) -> Result<Vec<(String, String)>, String> {
    let mut tokens: Vec<String> = stray.to_vec();
    if !at.is_empty() {
        tokens.push("--at".into());
        tokens.extend(at.iter().cloned());
    }
    parse_at_flag(&tokens)
}

// --- argument value parsers ---

/// A value parser for a number that errors as "NAME must be a number, got 'x'".
pub(crate) fn number<T: std::str::FromStr>(
    name: &'static str,
) -> impl Fn(&str) -> Result<T, String> + Clone + Send + Sync + 'static {
    move |s| {
        s.parse()
            .map_err(|_| format!("{name} must be a number, got '{s}'"))
    }
}

/// `number`, `boolean` or `text`.
pub fn value_type(s: &str) -> Result<ValueType, String> {
    match s {
        "number" => Ok(ValueType::Number),
        "boolean" => Ok(ValueType::Boolean),
        "text" => Ok(ValueType::Text),
        other => Err(format!("type must be number|boolean|text, got '{other}'")),
    }
}

/// `manual`, `on-load` or `interval:SECS`.
pub fn refresh_policy(s: &str) -> Result<RefreshPolicy, String> {
    match s {
        "manual" => Ok(RefreshPolicy::Manual),
        "on-load" => Ok(RefreshPolicy::OnLoad),
        other => match other.strip_prefix("interval:") {
            Some(secs) => secs
                .parse::<u64>()
                .map(|secs| RefreshPolicy::Interval { secs })
                .map_err(|_| "interval:SECS must be a number".to_string()),
            None => Err(format!(
                "unknown refresh policy '{other}': use manual | on-load | interval:SECS"
            )),
        },
    }
}

/// `col:cat-id:cat-name`, as import-sql and import-csv map a column.
pub fn dim_spec(spec: &str) -> Result<(String, CategoryId, String), String> {
    let parts: Vec<&str> = spec.splitn(3, ':').collect();
    let [col, id, name] = parts[..] else {
        return Err(format!(
            "dimension spec '{spec}' must be <col>:<cat-id>:<cat-name>"
        ));
    };
    let id = number::<u32>("<cat-id>")(id)?;
    Ok((col.to_string(), CategoryId(id), name.to_string()))
}

// --- helpers ---

/// Open an existing model. One that is not there (a file, or a `?model=`
/// name) is an error, not a new empty model: a mistyped name would
/// otherwise create one and run the command against it. So is a file that
/// is not a model. `init` and the imports [`create`] instead.
fn open(db: &str) -> Result<Store, String> {
    let found = Store::open_existing(db).map_err(|e| e.to_string())?;
    found.ok_or_else(|| {
        let db = improv_store::model_label(db);
        format!("no model at '{db}' (create one with: improv init {db})")
    })
}

/// Open a model, creating a local file (and its schema) when it is missing.
fn create(db: &str) -> Result<Store, String> {
    Store::open(db).map_err(|e| e.to_string())
}

/// Save a command's edit that changed no cell: every category, item,
/// measure, view and the meta, without a pass over the stored cells.
fn save_structure(store: &mut Store, model: &Model) -> Result<(), String> {
    let structure = ChangeSet {
        structure: true,
        ..Default::default()
    };
    store
        .save_changes(model, &structure)
        .map_err(|e| e.to_string())
}

// --- commands ---

fn cmd_init(db: &str) -> Result<(), String> {
    // Opening installs the schema; that is all `init` does. It must not save
    // an empty model: `save_model` retracts stored cells the model lacks, so
    // re-running `init` on a populated store would delete every cell.
    create(db)?;
    println!("initialized store at '{}'", improv_store::model_label(db));
    Ok(())
}

/// Refuse an `add-*` that would replace or shadow something: an id already
/// in use, or a name another category or measure has (formulas name both).
fn check_new(model: &Model, what: &str, id: u32, taken: bool, name: &str) -> Result<(), String> {
    if taken {
        return Err(format!("{what} id {id} is in use; pick another id"));
    }
    if let Some(c) = model.category_by_name(name) {
        return Err(format!("the name {name:?} is taken by category {}", c.id.0));
    }
    if let Some(m) = model.measure_by_name(name) {
        return Err(format!("the name {name:?} is taken by measure {}", m.id.0));
    }
    Ok(())
}

/// Refuse a derived measure that would replace another one, or be named like
/// one or like a category. Its own id and name is a redefine, but not of a
/// measure whose cells are typed, imported or bound to a table: the formula
/// would drop them.
fn check_definable(model: &Model, id: MeasureId, name: &str) -> Result<(), String> {
    if let Some(m) = model.measures.get(&id).filter(|m| m.name.0 != name) {
        return Err(format!(
            "measure id {} is in use by {}; pick another id",
            id.0, m.name.0
        ));
    }
    let typed = |m: &&Measure| m.is_input() && !model.external_calls.contains_key(&id);
    if model.measures.get(&id).filter(typed).is_some() {
        return Err(format!(
            "{name:?} is an input measure, and a formula would drop its cells: \
             give the formula an id and a name of its own"
        ));
    }
    if let Some(m) = model.measure_by_name(name).filter(|m| m.id != id) {
        return Err(format!("the name {name:?} is taken by measure {}", m.id.0));
    }
    if let Some(c) = model.category_by_name(name) {
        return Err(format!("the name {name:?} is taken by category {}", c.id.0));
    }
    Ok(())
}

fn cmd_add_category(db: &str, id: u32, name: &str) -> Result<(), String> {
    let id = CategoryId(id);
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    check_new(
        &model,
        "category",
        id.0,
        model.categories.contains_key(&id),
        name,
    )?;
    model.add_category(id, name);
    save_structure(&mut store, &model)?;
    println!("added category {} '{name}'", id.0);
    Ok(())
}

fn cmd_add_item(db: &str, id: u32, cat: u32, name: &str) -> Result<(), String> {
    let (id, cat) = (ItemId(id), CategoryId(cat));
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    if !model.categories.contains_key(&cat) {
        return Err(format!("no category with id {}", cat.0));
    }
    if model.items.contains_key(&id) {
        return Err(format!("item id {} is in use; pick another id", id.0));
    }
    if model.categories[&cat]
        .items
        .iter()
        .any(|i| model.items.get(i).is_some_and(|it| it.name.0 == name))
    {
        return Err(format!("category {} already has an item {name:?}", cat.0));
    }
    model.add_item(id, cat, name);
    save_structure(&mut store, &model)?;
    println!("added item {} '{name}' in category {}", id.0, cat.0);
    Ok(())
}

fn cmd_add_measure(
    db: &str,
    id: u32,
    name: &str,
    value_type: ValueType,
    kind: &str,
    category_names: &[String],
) -> Result<(), String> {
    let id = MeasureId(id);
    if kind == "derived" {
        return Err("add-measure adds input measures; add-derived or define adds a formula".into());
    }
    if kind != "input" {
        // H1-31: most likely the word was left out and this is a category.
        let cats: Vec<&str> = std::iter::once(kind)
            .chain(category_names.iter().map(String::as_str))
            .collect();
        let vt = format!("{value_type:?}").to_lowercase();
        return Err(format!(
            "expected the word 'input' after the type, before the categories, e.g. \
             improv add-measure {db} {} {name} {vt} input {}",
            id.0,
            cats.join(" ")
        ));
    }
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    check_new(
        &model,
        "measure",
        id.0,
        model.measures.contains_key(&id),
        name,
    )?;

    // Optional trailing args name the categories this measure ranges over,
    // resolved by name against the model, e.g. `... input Time Product`.
    let mut categories = Vec::new();
    for cat_name in category_names {
        let c = model
            .category_by_name(cat_name)
            .ok_or_else(|| format!("unknown category '{cat_name}'"))?;
        categories.push(c.id);
    }

    model.add_measure(Measure {
        id,
        name: Name(name.to_string()),
        value_type,
        categories,
        kind: MeasureKind::Input,
        description: None,
        format: None,
    });
    save_structure(&mut store, &model)?;
    println!("added input measure {} '{name}'", id.0);
    Ok(())
}

fn cmd_add_derived(db: &str, id: u32, name: &str, formula_text: &str) -> Result<(), String> {
    let id = MeasureId(id);

    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    check_definable(&model, id, name)?;

    // Parse the RHS expression, resolving measure/category names against the model.
    let formula_text = improv_core_model::Locale::from_env().canonicalize(formula_text);
    let formula = parser::parse_expr(&model.with_provisional(id, name), &formula_text)
        .map_err(|e| e.to_string())?;

    // The measure's type and categories, as the engine computes them (an
    // aggregation drops the categories it reduces).
    let (value_type, cats) = improv_engine::compiler::derived_shape(&model, id, name, &formula)
        .map_err(|e| e.to_string())?;
    let derived = Measure {
        id,
        name: Name(name.to_string()),
        value_type,
        categories: cats,
        kind: MeasureKind::Derived(formula),
        description: None,
        format: None,
    };
    add_shaped(&mut model, derived)?;
    check_acyclic(&model)?;
    save_structure(&mut store, &model)?;
    println!("added derived measure {} '{name}'", id.0);
    Ok(())
}

/// `define <db> <id> "<Target = ...>"` — create a measure from a definition
/// string. Supports an ordinary formula (`Target = Price * Quantity`) and the
/// external-call source form (`Target = CALL(func, ArgMeasure, ...)`). The SQL
/// source form is handled by `import-sql` (it needs a column→dimension mapping
/// beyond the query string). The target name is taken from the definition's LHS.
fn cmd_define(db: &str, id: u32, text: &str, refresh_policy: RefreshPolicy) -> Result<(), String> {
    let id = MeasureId(id);

    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;

    let text = improv_core_model::Locale::from_env().canonicalize(text);
    // A new measure may refer to itself (a PREV recurrence): parse with its
    // name provisionally known.
    let target = parser::parse_formula(&model, &text)
        .map(|f| f.target.0)
        .or_else(|_| {
            text.split('=')
                .next()
                .map(|t| t.trim().to_string())
                .ok_or(())
        })
        .unwrap_or_default();
    let parse_model = model.with_provisional(id, &target);
    let done = match parser::parse_definition(&parse_model, &text).map_err(|e| e.to_string())? {
        Definition::Formula(ft) => {
            check_definable(&model, id, &ft.target.0)?;
            let (value_type, cats) =
                improv_engine::compiler::derived_shape(&model, id, &ft.target.0, &ft.formula)
                    .map_err(|e| e.to_string())?;
            let derived = Measure {
                id,
                name: ft.target.clone(),
                value_type,
                categories: cats,
                kind: MeasureKind::Derived(ft.formula),
                description: None,
                format: None,
            };
            add_shaped(&mut model, derived)?;
            format!("defined derived measure {} '{}'", id.0, ft.target.0)
        }
        Definition::Call { target, func, args } => {
            check_definable(&model, id, &target.0)?;
            if !model.external_fns.contains_key(&func) {
                return Err(format!("external function '{func}' is not registered"));
            }
            // Resolve argument measure names to ids; the call's categories are
            // the union of its argument measures' categories.
            let mut arg_ids = Vec::new();
            let mut cats: Vec<CategoryId> = Vec::new();
            for a in &args {
                let m = model
                    .measures
                    .values()
                    .find(|m| m.name == *a)
                    .ok_or_else(|| format!("unknown argument measure '{}'", a.0))?;
                arg_ids.push(m.id);
                for c in &m.categories {
                    if !cats.contains(c) {
                        cats.push(*c);
                    }
                }
            }
            cats.sort_by_key(|c| c.0);
            // The measure is an Input measure populated by a host-side refresh
            // (`engine::external::refresh_external_measure`).
            model.add_measure(Measure {
                id,
                name: target.clone(),
                value_type: ValueType::Number,
                categories: cats,
                kind: MeasureKind::Input,
                description: None,
                format: None,
            });
            model.external_calls.insert(
                id,
                ExternalCall {
                    func: func.clone(),
                    arg_measures: arg_ids,
                    refresh_policy,
                },
            );
            format!(
                "defined external-call measure {} '{}' = {func}(...); run 'refresh-ext' to populate",
                id.0, target.0
            )
        }
        Definition::Sql { .. } => {
            return Err(
                "SQL(...) form: use 'import-sql' (it needs a column-to-dimension mapping)"
                    .to_string(),
            );
        }
        Definition::Lambda(lt) => {
            // The id names the lambda for good (calls store it); redefining
            // a name keeps its id.
            let id = model
                .lambda_by_name(&lt.name.0)
                .map_or(id.0, |(old, _)| old);
            if model.measure_by_name(&lt.name.0).is_some() {
                return Err(format!(
                    "'{}' is a measure; name the LAMBDA differently",
                    lt.name.0
                ));
            }
            if model.lambdas.get(&id).is_some_and(|l| l.name != lt.name) {
                return Err(format!("LAMBDA id {id} is taken"));
            }
            let params = lt.lambda.params.join(", ");
            model.lambdas.insert(id, lt.lambda);
            format!("defined LAMBDA {id} '{}'({params})", lt.name.0)
        }
    };
    check_acyclic(&model)?;
    save_structure(&mut store, &model)?;
    println!("{done}");
    Ok(())
}

/// Add derived measure `m`, or replace it, and give the formulas that read it
/// the shapes they now have. Refuse one that breaks a formula that worked.
fn add_shaped(model: &mut Model, m: Measure) -> Result<(), String> {
    let id = m.id;
    let broken = broken_formulas(model);
    model.add_measure(m);
    // A loop is `check_acyclic`'s to name, a broken formula the next line's.
    let _ = improv_engine::compiler::reshape(model, id);
    match newly_broken(model, &broken) {
        Some((id, why)) => Err(format!("{}: {why}", model.measures[&id].name)),
        None => Ok(()),
    }
}

/// Refuse to save formulas that depend on each other in a loop: the engine
/// could not build the model, so every later `eval` would fail.
fn check_acyclic(model: &Model) -> Result<(), String> {
    let derived: Vec<MeasureId> = model
        .measures
        .values()
        .filter(|m| m.is_derived())
        .map(|m| m.id)
        .collect();
    improv_engine::dataflow::derived_build_order(model, &derived)
        .map(drop)
        .map_err(|e| e.to_string())
}

/// `register-ext <db> <name> <arity> "<python body>"` — register a pure Python
/// external function (all Number args + Number result; the body binds `args`
/// and sets `result`). Enough to make `define ... CALL(name, ...)` usable from
/// the CLI; richer type signatures are a future flag.
fn cmd_register_ext(db: &str, name: &str, arity: u32, body: &str) -> Result<(), String> {
    use improv_core_model::{ExternalFn, Language};
    let arity = arity as usize;

    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    model.external_fns.insert(
        name.to_string(),
        ExternalFn {
            name: name.to_string(),
            language: Language::Python,
            body: body.to_string(),
            arg_types: vec![ValueType::Number; arity],
            return_type: ValueType::Number,
            pure: true,
        },
    );
    save_structure(&mut store, &model)?;
    println!("registered external function '{name}' (arity {arity})");
    Ok(())
}

/// `refresh-all <db> [source.sqlite]` — refresh every external-sourced measure:
/// all external-function (`CALL`) measures, plus all SQL-backed measures when a
/// SQLite source is given. This honors nothing about `RefreshPolicy` timing
/// itself — it is the manual "do it now" batch, and `serve-refresh` consults
/// the policy. Policy metadata is reported so it is visible. Each measure is
/// saved as it is refreshed, so one that fails costs only itself.
fn cmd_refresh_all(db: &str, source: Option<&str>) -> Result<(), String> {
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;

    // External-function measures need no external connection.
    // In id order, so the report is the same on every run.
    let mut ids: Vec<MeasureId> = model.external_calls.keys().copied().collect();
    ids.sort_by_key(|m| m.0);
    // SQL measures need the source database.
    let mut sql_ids: Vec<MeasureId> = model.sql_sources.keys().copied().collect();
    sql_ids.sort_by_key(|m| m.0);
    let conn = match source {
        Some(path) if !sql_ids.is_empty() => Some(open_source(path)?),
        _ => None,
    };
    if conn.is_some() {
        ids.extend(sql_ids);
    } else if !sql_ids.is_empty() {
        eprintln!(
            "note: {} SQL-backed measure(s) skipped (pass a source.sqlite to refresh them)",
            sql_ids.len()
        );
    }

    let (mut total, mut failed) = (0, 0);
    for &mid in &ids {
        match refresh_and_save(&mut store, &mut model, conn.as_ref(), mid) {
            Ok(n) => {
                match model.sql_sources.get(&mid).map(|s| s.refresh_policy) {
                    None => println!("refreshed external measure {} ({n} cells)", mid.0),
                    policy => println!("refreshed SQL measure {} ({n} cells) [{policy:?}]", mid.0),
                }
                total += n;
            }
            Err(e) => {
                eprintln!("measure {} not refreshed: {e}", mid.0);
                failed += 1;
            }
        }
    }
    println!("refresh-all: {total} cells refreshed");
    match failed {
        0 => Ok(()),
        _ => Err(format!("{failed} of {} measures not refreshed", ids.len())),
    }
}

/// Open a SQLite database to query. One that is missing is an error, not a
/// new empty file.
fn open_source(path: &str) -> Result<rusqlite::Connection, String> {
    use rusqlite::OpenFlags;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI;
    rusqlite::Connection::open_with_flags(path, flags).map_err(|e| format!("{path}: {e}"))
}

/// Refresh the external or SQL-backed measure `mid` and save it. On an error
/// neither `model` nor the store has changed. Returns the number of cells.
fn refresh_and_save(
    store: &mut Store,
    model: &mut Model,
    source: Option<&rusqlite::Connection>,
    mid: MeasureId,
) -> Result<usize, String> {
    // In a copy: a refresh that fails may have dropped the measure already.
    let mut next = model.clone();
    let n = match source {
        Some(conn) if !next.external_calls.contains_key(&mid) => {
            refresh_sql_measure(conn, &mut next, mid).map_err(|e| e.to_string())?
        }
        _ => {
            let timeout = improv_engine::external::DEFAULT_TIMEOUT;
            improv_engine::external::refresh_external_measure(&mut next, timeout, mid)
                .map_err(|e| e.to_string())?
        }
    };
    store
        .save_changes(&next, &ChangeSet::between(model, &next))
        .map_err(|e| e.to_string())?;
    *model = next;
    Ok(n)
}

/// `serve-refresh <db> [source.sqlite] [--tick SECS]` — a long-running daemon
/// that honors each measure's `RefreshPolicy`: on each tick it refreshes the
/// measures that are *due* (OnLoad once, Interval every N seconds), reloading
/// the model each cycle and saving each measure as it is refreshed. SQL
/// measures are refreshed only if a source.sqlite is given; external (CALL)
/// measures always can be. Ctrl-C to stop. The scheduling decision is the pure
/// `core_model::schedule::due_measures`.
fn cmd_serve_refresh(db: &str, source: Option<&str>, tick_secs: u64) -> Result<(), String> {
    use std::time::{Duration, Instant};

    let start = Instant::now();
    // last_run per measure, in whole seconds since `start`.
    let mut last_run: HashMap<MeasureId, u64> = HashMap::new();

    eprintln!("serve-refresh: honoring refresh policies every {tick_secs}s (Ctrl-C to stop)");
    // A model or a source that cannot be opened to begin with is a mistake in
    // the command. Later it may be back by the next tick.
    serve_refresh_tick(db, source, 0, &mut last_run)?;
    loop {
        std::thread::sleep(Duration::from_secs(tick_secs));
        let now = start.elapsed().as_secs();
        if let Err(e) = serve_refresh_tick(db, source, now, &mut last_run) {
            eprintln!("[{now}s] nothing refreshed: {e}");
        }
    }
}

/// One `serve-refresh` cycle at `now_secs`: reload the model, then refresh and
/// save every measure whose policy is due, recording it in `last_run`. One
/// that fails is logged, and stays due for the next tick. SQL measures are
/// skipped when no `source` is given.
fn serve_refresh_tick(
    db: &str,
    source: Option<&str>,
    now_secs: u64,
    last_run: &mut HashMap<MeasureId, u64>,
) -> Result<(), String> {
    use improv_core_model::schedule;

    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;

    // Gather policies from both source kinds.
    let mut policies: HashMap<MeasureId, RefreshPolicy> = HashMap::new();
    if source.is_some() {
        for (id, s) in &model.sql_sources {
            policies.insert(*id, s.refresh_policy);
        }
    }
    for (id, c) in &model.external_calls {
        policies.insert(*id, c.refresh_policy);
    }

    let due = schedule::due_measures(&policies, now_secs, last_run);
    if due.is_empty() {
        return Ok(());
    }
    let conn = source.map(open_source).transpose()?;
    for mid in due {
        match refresh_and_save(&mut store, &mut model, conn.as_ref(), mid) {
            Ok(n) => {
                last_run.insert(mid, now_secs);
                eprintln!("[{now_secs}s] refreshed measure {} ({n} cells)", mid.0);
            }
            Err(e) => eprintln!("[{now_secs}s] measure {} not refreshed: {e}", mid.0),
        }
    }
    Ok(())
}

/// `refresh-ext <db> <measure-id>` — (re)populate an external-call measure by
/// running its function over its argument measures, host-side.
fn cmd_refresh_ext(db: &str, measure: &str) -> Result<(), String> {
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    let mid = resolve_measure(&model, measure)?;
    let n = improv_engine::external::refresh_external_measure(
        &mut model,
        improv_engine::external::DEFAULT_TIMEOUT,
        mid,
    )
    .map_err(|e| e.to_string())?;
    store.save_model(&model).map_err(|e| e.to_string())?;
    println!("refreshed external measure {} ({n} cells)", mid.0);
    Ok(())
}

/// `scenario <db> <scenario-name> <measure-id> <value> [--at Cat=Item,...]`
/// — create or update a what-if scenario by adding one input-cell override.
/// Evaluate under it with `eval <db> <measure-id> --scenario <name>`.
fn cmd_scenario(
    db: &str,
    sname: &str,
    measure: &str,
    value_arg: &str,
    at: &[(String, String)],
) -> Result<(), String> {
    let sname = sname.to_string();

    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    let mid = resolve_measure(&model, measure)?;
    let value = parse_value(value_arg, settable(&model, mid)?)?;
    let coord = resolve_coord(&model, mid, at)?;

    // Find an existing scenario by name, else mint a new id.
    let existing = model
        .scenarios
        .values()
        .find(|s| s.name.0 == sname)
        .map(|s| s.id);
    let sid = existing.unwrap_or_else(|| {
        ScenarioId(
            model
                .scenarios
                .keys()
                .map(|s| s.0)
                .max()
                .map(|m| m + 1)
                .unwrap_or(1),
        )
    });
    let scenario = model.scenarios.entry(sid).or_insert_with(|| Scenario {
        id: sid,
        name: Name(sname.clone()),
        overrides: std::collections::HashMap::new(),
    });
    scenario.overrides.insert((mid, coord), value);
    save_structure(&mut store, &model)?;
    println!("scenario '{sname}': override on measure {} recorded", mid.0);
    Ok(())
}

/// The type of the values that may be set in `measure`, which is in the
/// model: a computed measure's cells are its formula's to set.
fn settable(model: &Model, measure: MeasureId) -> Result<ValueType, String> {
    let m = &model.measures[&measure];
    if !m.is_input() {
        return Err(format!(
            "measure {} {} is computed by its formula, not set: set one of its inputs",
            m.id.0, m.name.0
        ));
    }
    Ok(m.value_type)
}

fn cmd_set(
    db: &str,
    measure: &str,
    value_arg: &str,
    at: &[(String, String)],
) -> Result<(), String> {
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;

    let mid = resolve_measure(&model, measure)?;
    let value = parse_value(value_arg, settable(&model, mid)?)?;
    let coord = resolve_coord(&model, mid, at)?;

    model.set_input(mid, coord.clone(), value);
    store
        .save_changes(&model, &ChangeSet::cell(mid, coord))
        .map_err(|e| e.to_string())?;
    println!("set measure {}", mid.0);
    Ok(())
}

fn cmd_list(db: &str) -> Result<(), String> {
    let mut store = open(db)?;
    let model = store.load_model().map_err(|e| e.to_string())?;

    println!("categories:");
    for c in sorted_by(model.categories.values(), |c| c.id.0) {
        println!("  {} {}", c.id.0, c.name);
    }
    println!("items:");
    for it in sorted_by(model.items.values(), |i| i.id.0) {
        println!("  {} {} (category {})", it.id.0, it.name, it.category.0);
    }
    println!("measures:");
    for m in sorted_by(model.measures.values(), |m| m.id.0) {
        let kind = if m.is_input() { "input" } else { "derived" };
        println!("  {} {} [{}] {:?}", m.id.0, m.name, kind, m.value_type);
    }
    println!("views:");
    for v in sorted_by(model.views.values(), |v| v.id.0) {
        let measure = model
            .measures
            .get(&v.measure)
            .map_or("?", |m| m.name.0.as_str());
        let n = v.matrices().len();
        println!("  {} {} (measure {measure}, {n} matrices)", v.id.0, v.name);
    }
    println!("inputs:");
    for line in input_lines(&model) {
        println!("  {line}");
    }
    Ok(())
}

/// `save-view <db> <view-id> <name> <measure> [--rows ..] [--cols ..]`: write
/// a single-matrix `View` filled the way the GUI's `build_view` fills it:
/// `axis_order` = rows ++ cols ++ the measure's remaining categories (pages),
/// each page pinned to its lowest-id item, no filters, default geometry.
fn cmd_save_view(
    db: &str,
    id: u32,
    name: &str,
    measure: &str,
    rows: Option<&str>,
    cols: Option<&str>,
) -> Result<(), String> {
    let (id, name) = (ViewId(id), name.trim());
    if name.is_empty() {
        return Err("view name is required".into());
    }
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    let mid = resolve_measure(&model, measure)?;
    let cats = model.measures[&mid].categories.clone();
    // Rows then cols: named categories, or the next unused one by default.
    let mut order: Vec<CategoryId> = Vec::new();
    let mut counts = [0; 2];
    for (k, spec) in [rows, cols].into_iter().enumerate() {
        let picked: Vec<CategoryId> = match spec {
            Some(s) => s
                .split(',')
                .filter(|n| !n.is_empty())
                .map(|n| {
                    model
                        .category_by_name(n)
                        .map(|c| c.id)
                        .filter(|c| cats.contains(c))
                        .ok_or_else(|| format!("'{n}' is not a category of measure {}", mid.0))
                })
                .collect::<Result<_, _>>()?,
            None => cats
                .iter()
                .find(|c| !order.contains(c))
                .into_iter()
                .copied()
                .collect(),
        };
        for c in picked {
            if order.contains(&c) {
                return Err(format!("category {} is used twice", c.0));
            }
            order.push(c);
            counts[k] += 1;
        }
    }
    let pages: Vec<CategoryId> = cats
        .iter()
        .filter(|c| !order.contains(c))
        .copied()
        .collect();
    let mut primary = MatrixPlacement::new(mid);
    primary.page_items = pages
        .iter()
        .filter_map(|c| {
            Some((
                *c,
                *model.categories.get(c)?.items.iter().min_by_key(|i| i.0)?,
            ))
        })
        .collect();
    order.extend(pages);
    primary.axis_order = order;
    [primary.n_rows, primary.n_cols] = counts;
    model.add_view(View::from_matrices(
        id,
        Name(name.to_string()),
        primary,
        Vec::new(),
    ));
    save_structure(&mut store, &model)?;
    println!("saved view {} '{name}'", id.0);
    Ok(())
}

/// `format <db> <measure> <format>` (H1-22): set how a measure's numbers
/// are shown; `general` clears it.
fn cmd_format(db: &str, measure: &str, text: &str) -> Result<(), String> {
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    let mid = resolve_measure(&model, measure)?;
    let format = improv_core_model::NumberFormat::parse(text)?;
    let m = model.measures.get_mut(&mid).expect("resolved");
    if m.value_type != ValueType::Number {
        return Err(format!(
            "measure {} {} holds {:?} values, not numbers: it has no number format",
            mid.0, m.name.0, m.value_type
        ));
    }
    m.format = format;
    let name = m.name.0.clone();
    save_structure(&mut store, &model)?;
    println!(
        "measure {} '{name}' shows as {}",
        mid.0,
        format.unwrap_or_default()
    );
    Ok(())
}

/// A cell of `mid` as `show`, `eval` and `stream` print it: in the measure's
/// number format when it has one (H1-22), else `Display`'s General form.
fn shown(model: &Model, mid: MeasureId, v: &improv_engine::CellValue) -> String {
    match model.measures.get(&mid).and_then(|m| m.format) {
        Some(f) => v.formatted(Some(&f), &improv_core_model::Locale::from_env()),
        None => v.to_string(),
    }
}

fn cmd_show(db: &str, measure: &str) -> Result<(), String> {
    let mut store = open(db)?;
    let mid = measure_of(&mut store, measure)?;
    let model = store.load_partial(&[mid]).map_err(|e| e.to_string())?;
    let m = model
        .measures
        .get(&mid)
        .ok_or_else(|| format!("no measure with id {}", mid.0))?;

    let kind = if m.is_input() { "input" } else { "derived" };
    println!(
        "measure {} {} [{}] {:?}",
        m.id.0, m.name, kind, m.value_type
    );
    if let Some(d) = &m.description {
        println!("  description: {d}");
    }
    if let Some(f) = &m.format {
        println!("  format: {f}");
    }
    println!("  cells:");
    if m.format.is_some() {
        let mut lines: Vec<String> = (model.inputs.iter())
            .filter(|((m, _), _)| *m == mid)
            .map(|((_, coord), v)| {
                let text = match improv_engine::CellValue::from_model_value(v) {
                    Some(c @ improv_engine::CellValue::Num(_)) => shown(&model, mid, &c),
                    _ => fmt_value(v),
                };
                format!("{}::{{{}}} = {text}", mid.0, fmt_coord(&model, coord))
            })
            .collect();
        lines.sort();
        for line in lines {
            println!("    {line}");
        }
        return Ok(());
    }
    for line in input_lines(&model) {
        if line.starts_with(&format!("{}::", mid.0)) {
            println!("    {line}");
        }
    }
    Ok(())
}

fn cmd_export(db: &str) -> Result<(), String> {
    let mut store = open(db)?;
    let model = store.load_model().map_err(|e| e.to_string())?;
    let json = improv_core_model::json::to_string_pretty(&model).map_err(|e| e.to_string())?;
    println!("{json}");
    Ok(())
}

/// A measure argument as an id, if it is one (H1-25): all digits. A
/// measure whose name is all digits is named by its id.
fn id_arg(s: &str) -> Option<Result<MeasureId, String>> {
    (!s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())).then(|| {
        s.parse()
            .map(MeasureId)
            .map_err(|_| format!("measure id {s} is too large"))
    })
}

/// The measure an argument names, by id or by name, which must exist.
fn resolve_measure(model: &Model, s: &str) -> Result<MeasureId, String> {
    match id_arg(s) {
        Some(Ok(id)) if !model.measures.contains_key(&id) => {
            Err(format!("no measure with id {}", id.0))
        }
        Some(id) => id,
        None => measure_named(model, s),
    }
}

/// The id a measure argument names, read before a load of its closure
/// (`show`, `eval`): a name is looked up in the structure alone. An id
/// need not exist; the caller says so.
fn measure_of(store: &mut Store, s: &str) -> Result<MeasureId, String> {
    match id_arg(s) {
        Some(id) => id,
        None => measure_named(&store.load_partial(&[]).map_err(|e| e.to_string())?, s),
    }
}

/// The one measure called `name`. An unknown name lists the measures,
/// nearest first; a name two measures share (a file from before H1-9)
/// gives their ids.
fn measure_named(model: &Model, name: &str) -> Result<MeasureId, String> {
    const SHOWN: usize = 8;
    let mut hits: Vec<u32> = (model.measures.values())
        .filter(|m| m.name.0 == name)
        .map(|m| m.id.0)
        .collect();
    hits.sort_unstable();
    match hits[..] {
        [id] => return Ok(MeasureId(id)),
        [_, _, ..] => {
            let ids: Vec<String> = hits.iter().map(u32::to_string).collect();
            return Err(format!(
                "{} measures are named '{name}' (ids {}): give the id",
                hits.len(),
                ids.join(", ")
            ));
        }
        [] => {}
    }
    let lower = name.to_lowercase();
    let mut all: Vec<(usize, u32, &str)> = (model.measures.values())
        .map(|m| {
            let d = improv_core_model::functions::edit_distance(&m.name.0.to_lowercase(), &lower);
            (d, m.id.0, m.name.0.as_str())
        })
        .collect();
    if all.is_empty() {
        return Err(format!(
            "no measure named '{name}': the model has no measures"
        ));
    }
    all.sort_unstable();
    let shown: Vec<String> = (all.iter().take(SHOWN))
        .map(|(_, id, n)| format!("{n} ({id})"))
        .collect();
    let more = if all.len() > SHOWN { ", …" } else { "" };
    Err(format!(
        "no measure named '{name}'; the measures are {}{more}",
        shown.join(", ")
    ))
}

fn cmd_eval(db: &str, measure: &str, scenario: Option<&str>) -> Result<(), String> {
    let mut store = open(db)?;
    let mid = measure_of(&mut store, measure)?;
    // load_partial loads only mid's dependency closure (its formula chain /
    // external-call args), not every cell of every measure in the store --
    // see .agent/steering/AGENT_OUT_OF_CORE_DESIGN.md §4.
    let base = store.load_partial(&[mid]).map_err(|e| e.to_string())?;

    // Optional `--scenario NAME`: evaluate under a what-if overlay.
    let model = match scenario {
        Some(name) => {
            let sid = base
                .scenario_by_name(name)
                .ok_or_else(|| format!("no scenario named '{name}'"))?
                .id;
            base.with_scenario(sid)
        }
        None => base,
    };

    let m = model
        .measures
        .get(&mid)
        .ok_or_else(|| format!("no measure with id {}", mid.0))?;
    if !m.is_derived() {
        return Err(format!(
            "measure {} '{}' is an input measure; use `show` to see its cells",
            mid.0, m.name
        ));
    }
    let name = m.name.to_string();

    let out = improv_engine::dataflow::evaluate(&model, &[mid]).map_err(|e| e.to_string())?;
    let cells = out.get(&mid).ok_or_else(|| match m.formula_disabled() {
        true => format!("the formula of {name} is switched off, so it has no cells"),
        false => "engine produced no result for this measure".to_string(),
    })?;

    // Render each coordinate key (Vec<(cat_id, item_id)>) with readable names,
    // and each value via CellValue's Display (number / bool / text / #ERR).
    let mut rows: Vec<(String, String)> = cells
        .iter()
        .map(|(k, v)| (render_coord_key(&model, k), shown(&model, mid, v)))
        .collect();
    rows.sort_by(|a, b| a.0.cmp(&b.0));

    println!("eval {} '{name}' ({} cells):", mid.0, rows.len());
    for (coord, v) in rows {
        println!("  {name}[{coord}] = {v}");
    }
    Ok(())
}

/// Render an engine coordinate key `[(cat_id, item_id), ...]` as
/// `Cat=Item, Cat=Item` using model names (falling back to ids).
fn render_coord_key(model: &Model, key: &[(u32, u32)]) -> String {
    key.iter()
        .map(|(c, i)| {
            let cat = model
                .categories
                .get(&CategoryId(*c))
                .map(|c| c.name.0.clone())
                .unwrap_or_else(|| c.to_string());
            let item = model
                .items
                .get(&ItemId(*i))
                .map(|it| it.name.0.clone())
                .unwrap_or_else(|| i.to_string());
            format!("{cat}={item}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Run an import into the model at `db`, which is made if there is none, and
/// save it. Returns the number of cells `run` says it imported.
fn import(db: &str, run: impl Fn(&mut Model) -> Result<usize, String>) -> Result<usize, String> {
    let mut store = match Store::open_existing(db).map_err(|e| e.to_string())? {
        Some(store) => store,
        None => {
            // An import that fails leaves no new store behind.
            run(&mut Model::new())?;
            create(db)?
        }
    };
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    // An import may give a measure another type or other categories. A formula
    // that did not build before is no reason to refuse one: it may mend it.
    let broken = broken_formulas(&model);
    let n = run(&mut model)?;
    if let Some((id, why)) = newly_broken(&model, &broken) {
        let name = &model.measures[&id].name;
        return Err(format!(
            "nothing imported: it would break the formula of {name}: {why}"
        ));
    }
    store.save_model(&model).map_err(|e| e.to_string())?;
    Ok(n)
}

/// The derived measures whose formulas do not compile, by id, and why.
fn broken_formulas(model: &Model) -> Vec<(MeasureId, String)> {
    let ctx = improv_engine::compiler::CompileContext::for_model(model);
    sorted_by(model.measures.values(), |m| m.id.0)
        .into_iter()
        .filter_map(|m| match &m.kind {
            MeasureKind::Derived(f) => improv_engine::compiler::compile_formula(&ctx, m.id, f)
                .err()
                .map(|e| (m.id, e.to_string())),
            MeasureKind::Input => None,
        })
        .collect()
}

/// The first formula that does not compile and is not in `before`, and why.
fn newly_broken(model: &Model, before: &[(MeasureId, String)]) -> Option<(MeasureId, String)> {
    let known = |id| before.iter().any(|b| b.0 == id);
    (broken_formulas(model).into_iter()).find(|b| !known(b.0))
}

fn cmd_import_sql(a: args::ImportSql) -> Result<(), String> {
    let measure_id = MeasureId(a.measure);
    let (source, measure_name) = (a.source.as_str(), a.name);
    let (query, value_column, refresh_policy) = (a.query, a.value_col, a.refresh);
    let dimensions = a
        .dims
        .into_iter()
        .map(|(column, category_id, category_name)| DimensionMapping {
            column,
            category_id,
            category_name,
        })
        .collect();
    let db = a.db.as_str();

    let conn = open_source(source)?;
    let spec = ImportSpec {
        query,
        dimensions,
        value_column,
        measure_id,
        measure_name: measure_name.clone(),
        item_id_base: 1_000_000, // above hand-assigned ids; avoids collisions
        refresh_policy,
    };

    // add_sql_measure imports AND records a refreshable SqlSource on the model.
    let n = import(db, |model| {
        add_sql_measure(&conn, model, &spec).map_err(|e| e.to_string())
    })?;
    println!(
        "imported {n} cells into SQL-backed measure {} '{measure_name}' (refresh with refresh-sql)",
        measure_id.0
    );
    Ok(())
}

fn cmd_refresh_sql(db: &str, source: &str, measure: &str) -> Result<(), String> {
    let conn = open_source(source)?;
    let mut store = open(db)?;
    let mut model = store.load_model().map_err(|e| e.to_string())?;
    let measure_id = resolve_measure(&model, measure)?;
    let n = refresh_sql_measure(&conn, &mut model, measure_id).map_err(|e| e.to_string())?;
    store.save_model(&model).map_err(|e| e.to_string())?;
    println!("refreshed measure {} from SQL: {n} cells", measure_id.0);
    Ok(())
}

fn cmd_export_sql(
    db: &str,
    target: &str,
    measure: &str,
    table: &str,
    value_column: &str,
) -> Result<(), String> {
    let mut store = open(db)?;
    let model = store.load_model().map_err(|e| e.to_string())?;
    let measure_id = resolve_measure(&model, measure)?;
    let conn = rusqlite::Connection::open(target).map_err(|e| e.to_string())?;
    let n = export_measure(&conn, &model, measure_id, table, value_column)
        .map_err(|e| e.to_string())?;
    println!(
        "exported {n} cells from measure {} to table '{table}'",
        measure_id.0
    );
    Ok(())
}

/// `import-csv <db> <file.csv> <measure-id> <measure-name> <value-col> \
///     <dim-col:cat-id:cat-name> [...] [--tsv] [--no-header]`
/// Mirrors import-sql's dimension-mapping syntax. `<value-col>`/`<dim-col>` are
/// header names by default (or 0-based indices with `--no-header`). Delimiter
/// is comma unless `--tsv` is given or the file ends in `.tsv`.
fn cmd_import_csv(a: args::ImportCsv) -> Result<(), String> {
    let (db, path) = (a.db.as_str(), a.file.as_str());
    let measure_id = MeasureId(a.measure);
    let (measure_name, value_col) = (a.name, a.value_col.as_str());
    let has_header = !a.no_header;
    let tsv = a.tsv || path.ends_with(".tsv");
    let delimiter = if tsv { b'\t' } else { b',' };
    let col_ref = |s: &str| -> improv_storage_csv::ColumnRef {
        if has_header {
            improv_storage_csv::ColumnRef::Name(s.to_string())
        } else {
            s.parse::<usize>()
                .map(improv_storage_csv::ColumnRef::Index)
                .unwrap_or_else(|_| improv_storage_csv::ColumnRef::Name(s.to_string()))
        }
    };
    let dimensions = a
        .dims
        .iter()
        .map(
            |(column, category_id, name)| improv_storage_csv::DimensionMapping {
                column: col_ref(column),
                category_id: *category_id,
                category_name: name.clone(),
            },
        )
        .collect();

    let spec = improv_storage_csv::ImportSpec {
        path: path.into(),
        delimiter,
        has_header,
        measure_id,
        measure_name: measure_name.clone(),
        value_type: ValueType::Number,
        value_column: col_ref(value_col),
        dimensions,
        item_id_base: 1_000_000,
        max_records: None,
    };

    let n = import(db, |model| {
        improv_storage_csv::import_csv(model, &spec).map_err(|e| format!("{path}: {e}"))
    })?;
    println!(
        "imported {n} cells into measure {} '{measure_name}'",
        measure_id.0
    );
    Ok(())
}

/// `export-csv <db> <target.csv> <measure> [--tsv]`
fn cmd_export_csv(db: &str, target: &str, measure: &str, tsv: bool) -> Result<(), String> {
    let tsv = tsv || target.ends_with(".tsv");
    let delimiter = if tsv { b'\t' } else { b',' };

    let mut store = open(db)?;
    let model = store.load_model().map_err(|e| e.to_string())?;
    let measure_id = resolve_measure(&model, measure)?;
    let n = improv_storage_csv::export_measure_csv(
        &model,
        measure_id,
        std::path::Path::new(target),
        delimiter,
    )
    .map_err(|e| e.to_string())?;
    println!(
        "exported {n} rows from measure {} to {target}",
        measure_id.0
    );
    Ok(())
}

// --- parsing / resolution ---

fn parse_value(s: &str, vt: ValueType) -> Result<Value, String> {
    match vt {
        ValueType::Number => match s.parse::<f64>() {
            // "nan", "inf" and "1e999" parse, but no store takes them.
            Ok(n) if !n.is_finite() => Err(format!("value must be a finite number, got '{s}'")),
            Ok(n) => Ok(Value::Number(n)),
            Err(_) => Err(format!("value must be a number, got '{s}'")),
        },
        ValueType::Boolean => match s {
            "true" => Ok(Value::Boolean(true)),
            "false" => Ok(Value::Boolean(false)),
            other => Err(format!("value must be true|false, got '{other}'")),
        },
        ValueType::Text => Ok(Value::Text(s.to_string())),
        other => Err(format!("cannot set a {other:?} measure from the CLI")),
    }
}

/// Collect the `--at` coordinate pairs. Absent flag => empty (scalar cell).
///
/// Accepts every spelling of the same coordinate, merged in order:
/// `--at A=x,B=y`, `--at A=x --at B=y`, and `--at A=x B=y` (each `--at` takes
/// the following `Cat=Item` tokens up to the next flag). A category named twice
/// is an error, not a silent last-wins.
///
/// Rejects any other argument rather than ignoring it. Silently discarding
/// stray tokens meant `set db 100 10 Product=A` (the `--at` forgotten) reported
/// success and wrote a cell at the EMPTY coordinate — a dimensionally invalid
/// cell on a measure declared over `Product`, created with no diagnostic.
fn parse_at_flag(rest: &[String]) -> Result<Vec<(String, String)>, String> {
    let is_pair = |t: &str| t.contains('=') && !t.starts_with("--");
    let mut out: Vec<(String, String)> = Vec::new();
    let mut it = rest.iter().peekable();
    while let Some(tok) = it.next() {
        if tok != "--at" {
            return Err(if out.is_empty() && is_pair(tok) {
                format!("unexpected argument '{tok}' — did you mean '--at {tok}'?")
            } else {
                format!("unexpected argument '{tok}' (expected --at Cat=Item,...)")
            });
        }
        let mut took = false;
        while let Some(spec) = it.next_if(|t| is_pair(t)) {
            took = true;
            for (cat, item) in parse_pairs(spec)? {
                if out.iter().any(|(c, _)| *c == cat) {
                    return Err(format!("--at names category '{cat}' more than once"));
                }
                out.push((cat, item));
            }
        }
        if !took {
            return Err("--at needs an argument, e.g. Time=2025".to_string());
        }
    }
    Ok(out)
}

/// The pairs of `Cat=Item,Cat=Item,...`. An item's name may hold a comma: a
/// part with no `=` goes on with the item before it.
fn parse_pairs(spec: &str) -> Result<Vec<(String, String)>, String> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in spec.split(',') {
        match (part.split_once('='), out.last_mut()) {
            (Some((cat, item)), _) => out.push((cat.trim().into(), item.into())),
            (None, Some((_, item))) => {
                item.push(',');
                item.push_str(part);
            }
            (None, None) => return Err(format!("--at pair must be Cat=Item, got '{part}'")),
        }
    }
    for (_, item) in &mut out {
        *item = item.trim().into();
    }
    Ok(out)
}

/// Resolve name pairs to a `Coordinate` using the model.
/// Resolve `Cat=Item` name pairs into a `Coordinate`, checking it names exactly
/// the dimensions `measure` is declared over.
///
/// Without that check a wrong or missing `--at` wrote a cell at a coordinate the
/// measure has no cell for — it saved, reported success, and then evaluated to
/// nothing, because the engine joins on the declared dimensions.
fn resolve_coord(
    model: &Model,
    measure: MeasureId,
    pairs: &[(String, String)],
) -> Result<Coordinate, String> {
    let mut coord = Coordinate::new();
    for (cat_name, item_name) in pairs {
        let cat = model
            .category_by_name(cat_name)
            .ok_or_else(|| format!("no category named '{cat_name}'"))?;
        let item = model
            .items
            .values()
            .find(|i| i.category == cat.id && i.name.0 == *item_name)
            .ok_or_else(|| {
                let why = format!("no item named '{item_name}' in category '{cat_name}'");
                match item_name.split_once(',') {
                    // More likely a pair without its category than a name.
                    Some((_, rest)) => {
                        let rest = rest.trim();
                        format!("{why}: --at pair must be Cat=Item, got '{rest}'")
                    }
                    None => why,
                }
            })?;
        coord = coord.with(cat.id, item.id);
    }

    let Some(m) = model.measures.get(&measure) else {
        return Ok(coord);
    };
    // An empty `categories` means the measure never DECLARED its dimensions
    // (`add-measure ... input` with no trailing category names) — they are
    // inferred from use, so any coordinate is legitimate and there is nothing to
    // check against. Only validate when the declaration exists.
    if m.categories.is_empty() {
        return Ok(coord);
    }
    let name_of = |c: &CategoryId| {
        model
            .categories
            .get(c)
            .map(|c| c.name.0.clone())
            .unwrap_or_else(|| format!("category {}", c.0))
    };
    let given: Vec<CategoryId> = coord.categories().collect();
    let missing: Vec<String> = m
        .categories
        .iter()
        .filter(|c| !given.contains(c))
        .map(&name_of)
        .collect();
    let extra: Vec<String> = given
        .iter()
        .filter(|c| !m.categories.contains(c))
        .map(&name_of)
        .collect();
    if !missing.is_empty() || !extra.is_empty() {
        let mut why = Vec::new();
        if !missing.is_empty() {
            why.push(format!("missing {}", missing.join(", ")));
        }
        if !extra.is_empty() {
            why.push(format!("not a dimension of it: {}", extra.join(", ")));
        }
        return Err(format!(
            "measure {} '{}' is declared over [{}], but --at gave [{}] — {}",
            measure.0,
            m.name,
            m.categories
                .iter()
                .map(&name_of)
                .collect::<Vec<_>>()
                .join(", "),
            given.iter().map(&name_of).collect::<Vec<_>>().join(", "),
            why.join("; "),
        ));
    }
    Ok(coord)
}

// --- formatting ---

fn sorted_by<'a, T, K: Ord>(
    values: impl Iterator<Item = &'a T>,
    key: impl Fn(&T) -> K,
) -> Vec<&'a T> {
    let mut v: Vec<&T> = values.collect();
    v.sort_by_key(|x| key(x));
    v
}

/// One line per input cell: `MID::{coord} = value` with names where possible.
fn input_lines(model: &Model) -> Vec<String> {
    let mut lines: Vec<String> = model
        .inputs
        .iter()
        .map(|((mid, coord), val)| {
            let coord_str = fmt_coord(model, coord);
            format!("{}::{{{}}} = {}", mid.0, coord_str, fmt_value(val))
        })
        .collect();
    lines.sort();
    lines
}

fn fmt_coord(model: &Model, coord: &Coordinate) -> String {
    coord
        .dims
        .iter()
        .map(|(cat, item)| {
            let cn = model
                .categories
                .get(cat)
                .map(|c| c.name.0.clone())
                .unwrap_or_else(|| cat.0.to_string());
            let inm = model
                .items
                .get(item)
                .map(|i| i.name.0.clone())
                .unwrap_or_else(|| item.0.to_string());
            format!("{cn}={inm}")
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn fmt_value(v: &Value) -> String {
    match v {
        Value::Number(n) => n.to_string(),
        Value::Boolean(b) => b.to_string(),
        Value::Text(s) => format!("{s:?}"),
        Value::Error(e) => e.kind.code().to_string(),
        other => format!("{other:?}"),
    }
}

#[cfg(test)]
#[cfg_attr(coverage_nightly, coverage(off))]
mod tests {
    use super::*;

    /// Parse `args` as the command line and run it.
    fn run_args(args: &[String]) -> Result<(), String> {
        let argv = std::iter::once("improv".to_string()).chain(args.iter().cloned());
        run(Cli::try_parse_from(argv).map_err(|e| usage_message(&e))?)
    }

    #[test]
    fn refresh_flag_parses_all_forms() {
        assert_eq!(refresh_policy("manual").unwrap(), RefreshPolicy::Manual);
        assert_eq!(refresh_policy("on-load").unwrap(), RefreshPolicy::OnLoad);
        assert_eq!(
            refresh_policy("interval:30").unwrap(),
            RefreshPolicy::Interval { secs: 30 }
        );
        assert!(refresh_policy("hourly").is_err());
        assert!(refresh_policy("interval:x").is_err());
    }

    /// Usage errors keep the hand parser's wording.
    #[test]
    fn usage_errors_read_as_before() {
        let cases: &[(&[&str], &str)] = &[
            (&["frob"], "unknown command 'frob'"),
            (&["init"], "missing argument <db>"),
            (
                &["add-measure", "m", "1", "X"],
                "missing argument <type>; missing argument <input>",
            ),
            (&["stream", "m"], "stream needs at least one target measure"),
            (
                &["import-csv", "m", "f", "1", "n", "v"],
                "at least one dimension mapping is required",
            ),
            (
                &["set", "m", "1", "2", "--at"],
                "--at needs an argument, e.g. Time=2025",
            ),
            (&["eval", "m", "1", "--scenario"], "--scenario needs a name"),
            (
                &["serve-refresh", "m", "--tick"],
                "--tick needs a value in seconds",
            ),
            (
                &["save-view", "m", "1", "v", "x", "--rows"],
                "--rows needs a value",
            ),
            (
                &["add-item", "m", "1", "x", "I"],
                "<category-id> must be a number, got 'x'",
            ),
            (
                &["serve-refresh", "m", "--tick", "x"],
                "--tick SECS must be a number, got 'x'",
            ),
            (
                &["import-sql", "m", "s", "1", "n", "q", "v", "t:x:T"],
                "<cat-id> must be a number",
            ),
            (
                &["add-measure", "m", "1", "X", "date", "input"],
                "got 'date'",
            ),
            (&["list", "m", "extra"], "unexpected argument 'extra'"),
            (&["export-csv", "m", "t", "1", "--tsv=yes"], "--tsv"),
        ];
        for (args, want) in cases {
            let err = run_args(&s(args)).unwrap_err();
            assert!(err.contains(want), "{args:?}: want '{want}' in '{err}'");
        }
    }

    fn tmp_db() -> String {
        let p = std::env::temp_dir().join(format!(
            "improv_cli_test_{}_{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        p.to_string_lossy().into_owned()
    }

    fn s(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| a.to_string()).collect()
    }

    #[test]
    fn full_round_trip() {
        let db = tmp_db();
        let _guard = scopeguard(&db);

        run_args(&s(&["init", &db])).unwrap();
        run_args(&s(&["add-category", &db, "1", "Product"])).unwrap();
        run_args(&s(&["add-item", &db, "20", "1", "WidgetA"])).unwrap();
        run_args(&s(&["add-measure", &db, "100", "Price", "number", "input"])).unwrap();
        run_args(&s(&["set", &db, "100", "10.5", "--at", "Product=WidgetA"])).unwrap();

        let mut store = Store::open(&db).unwrap();
        let model = store.load_model().unwrap();

        assert!(model.category_by_name("Product").is_some());
        assert!(model
            .items
            .values()
            .any(|i| (i.name.0.as_str(), i.category) == ("WidgetA", CategoryId(1))));
        let m = model.measure_by_name("Price").unwrap();
        assert_eq!(m.value_type as u8, ValueType::Number as u8);
        assert!(m.is_input());

        let coord = Coordinate::from_pairs([(CategoryId(1), ItemId(20))]);
        assert_eq!(
            model.input(MeasureId(100), &coord),
            Some(&Value::Number(10.5))
        );
    }

    /// Re-running `init` on a populated store must not wipe its cells.
    #[test]
    fn init_on_existing_store_keeps_cells() {
        let db = tmp_db();
        let _guard = scopeguard(&db);
        run_args(&s(&["init", &db])).unwrap();
        run_args(&s(&["add-category", &db, "1", "Product"])).unwrap();
        run_args(&s(&["add-item", &db, "20", "1", "WidgetA"])).unwrap();
        run_args(&s(&["add-measure", &db, "100", "Price", "number", "input"])).unwrap();
        run_args(&s(&["set", &db, "100", "10.5", "--at", "Product=WidgetA"])).unwrap();
        run_args(&s(&["init", &db])).unwrap();
        let model = Store::open(&db).unwrap().load_model().unwrap();
        assert_eq!(model.inputs.len(), 1);
    }

    #[test]
    fn bad_input_does_not_panic() {
        let db = tmp_db();
        let _guard = scopeguard(&db);
        run_args(&s(&["init", &db])).unwrap();
        run_args(&s(&["add-measure", &db, "1", "M", "number", "input"])).unwrap();

        // non-numeric value for a number measure -> Err, not panic.
        assert!(run_args(&s(&["set", &db, "1", "notanumber"])).is_err());
        // unknown category name -> Err.
        run_args(&s(&["add-measure", &db, "2", "M2", "number", "input"])).unwrap();
        assert!(run_args(&s(&["set", &db, "2", "1", "--at", "Nope=X"])).is_err());
        // unknown command -> Err.
        assert!(run_args(&s(&["frobnicate"])).is_err());
    }

    fn parse_value_covers_types() {
        assert!(matches!(
            parse_value("1.5", ValueType::Number),
            Ok(Value::Number(_))
        ));
        assert!(matches!(
            parse_value("true", ValueType::Boolean),
            Ok(Value::Boolean(true))
        ));
        assert!(matches!(
            parse_value("hi", ValueType::Text),
            Ok(Value::Text(_))
        ));
        assert!(parse_value("nope", ValueType::Boolean).is_err());
    }

    #[test]
    fn value_parsing() {
        parse_value_covers_types();
    }

    // tiny RAII temp-file cleanup, no external crate.
    struct Guard(String);
    impl Drop for Guard {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    fn scopeguard(db: &str) -> Guard {
        Guard(db.to_string())
    }

    #[test]
    fn derived_formula_eval() {
        // Full v1 flow through the CLI: dimensioned inputs, a derived measure
        // defined from a textual formula, evaluated through the engine.
        let db = tmp_db();
        let _guard = scopeguard(&db);

        run_args(&s(&["init", &db])).unwrap();
        run_args(&s(&["add-category", &db, "1", "Time"])).unwrap();
        run_args(&s(&["add-category", &db, "2", "Product"])).unwrap();
        run_args(&s(&["add-item", &db, "10", "1", "Y2025"])).unwrap();
        run_args(&s(&["add-item", &db, "20", "2", "WidgetA"])).unwrap();
        run_args(&s(&[
            "add-measure",
            &db,
            "100",
            "Price",
            "number",
            "input",
            "Product",
        ]))
        .unwrap();
        run_args(&s(&[
            "add-measure",
            &db,
            "101",
            "Quantity",
            "number",
            "input",
            "Time",
            "Product",
        ]))
        .unwrap();
        run_args(&s(&["set", &db, "100", "10", "--at", "Product=WidgetA"])).unwrap();
        run_args(&s(&[
            "set",
            &db,
            "101",
            "7",
            "--at",
            "Time=Y2025,Product=WidgetA",
        ]))
        .unwrap();

        // Define a derived measure from a textual formula.
        run_args(&s(&[
            "add-derived",
            &db,
            "102",
            "Revenue",
            "Price * Quantity",
        ]))
        .unwrap();

        // The derived measure exists, is derived, and inferred its categories.
        let mut store = Store::open(&db).unwrap();
        let model = store.load_model().unwrap();
        let rev = model.measure_by_name("Revenue").unwrap();
        assert!(rev.is_derived());
        assert_eq!(rev.categories.len(), 2);

        // The engine computes Revenue[Y2025,WidgetA] = 10 * 7 = 70.
        let out = improv_engine::dataflow::evaluate(&model, &[MeasureId(102)]).unwrap();
        let cells = out.get(&MeasureId(102)).unwrap();
        let mut key = vec![(1u32, 10u32), (2u32, 20u32)];
        key.sort();
        assert_eq!(
            cells.get(key.as_slice()).and_then(|v| v.as_num()),
            Some(70.0)
        );

        // `eval` on an input measure is a clear error, not a crash.
        assert!(run_args(&s(&["eval", &db, "100"])).is_err());
    }

    #[test]
    fn import_sql_creates_measure_and_cells() {
        let db = tmp_db();
        let _guard = scopeguard(&db);
        // A source SQLite DB with a sales table.
        let src = format!("{db}.src.sqlite");
        let _sguard = scopeguard(&src);
        {
            let conn = rusqlite::Connection::open(&src).unwrap();
            conn.execute_batch(
                "CREATE TABLE sales(t TEXT,p TEXT,r REAL);
                 INSERT INTO sales VALUES('2025','A',1000.0),('2025','B',500.0);",
            )
            .unwrap();
        }

        run_args(&s(&["init", &db])).unwrap();
        run_args(&s(&[
            "import-sql",
            &db,
            &src,
            "100",
            "Revenue",
            "SELECT t,p,r FROM sales",
            "r",
            "t:1:Time",
            "p:2:Product",
        ]))
        .unwrap();

        let mut store = Store::open(&db).unwrap();
        let model = store.load_model().unwrap();
        let m = model.measure_by_name("Revenue").unwrap();
        assert!(m.is_input());
        assert_eq!(m.categories.len(), 2);
        assert_eq!(model.inputs.len(), 2);
        assert_eq!(model.category_by_name("Time").unwrap().items.len(), 1); // just 2025
        assert_eq!(model.category_by_name("Product").unwrap().items.len(), 2);
    }

    pub(crate) fn stream_test_model() -> Model {
        let mut m = Model::new();
        let (t, p) = (CategoryId(1), CategoryId(2));
        m.add_category(t, "Time");
        m.add_category(p, "Product");
        m.add_item(ItemId(10), t, "2025");
        m.add_item(ItemId(20), p, "WidgetA");
        m.add_measure(Measure {
            id: MeasureId(100),
            name: Name("Price".into()),
            value_type: ValueType::Number,
            categories: vec![p],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(101),
            name: Name("Quantity".into()),
            value_type: ValueType::Number,
            categories: vec![t, p],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        m.add_measure(Measure {
            id: MeasureId(102),
            name: Name("Revenue".into()),
            value_type: ValueType::Number,
            categories: vec![t, p],
            kind: MeasureKind::Derived(improv_core_model::Formula::new(
                improv_core_model::Expr::BinaryOp(
                    improv_core_model::BinaryOp::Mul,
                    Box::new(improv_core_model::Expr::Ref(
                        MeasureId(100),
                        improv_core_model::DimensionSpec::default(),
                    )),
                    Box::new(improv_core_model::Expr::Ref(
                        MeasureId(101),
                        improv_core_model::DimensionSpec::default(),
                    )),
                ),
            )),
            description: None,
            format: None,
        });
        m.set_input(
            MeasureId(100),
            Coordinate::from_pairs([(p, ItemId(20))]),
            Value::Number(10.0),
        );
        m.set_input(
            MeasureId(101),
            Coordinate::from_pairs([(t, ItemId(10)), (p, ItemId(20))]),
            Value::Number(5.0),
        );
        m
    }

    #[test]
    fn resolve_measure_by_id_or_name() {
        let mut m = stream_test_model();
        assert_eq!(resolve_measure(&m, "100").unwrap(), MeasureId(100));
        assert_eq!(resolve_measure(&m, "Price").unwrap(), MeasureId(100));
        assert_eq!(
            resolve_measure(&m, "Prise").unwrap_err(),
            "no measure named 'Prise'; the measures are Price (100), Revenue (102), \
             Quantity (101)"
        );
        assert_eq!(
            resolve_measure(&m, "9999").unwrap_err(),
            "no measure with id 9999"
        );
        assert_eq!(
            resolve_measure(&m, "99999999999").unwrap_err(),
            "measure id 99999999999 is too large"
        );
        // H1-25: all digits is an id, even when a measure has that name.
        let mut dup = m.measures[&MeasureId(100)].clone();
        (dup.id, dup.name) = (MeasureId(7), Name("2025".into()));
        m.add_measure(dup.clone());
        assert_eq!(
            resolve_measure(&m, "2025").unwrap_err(),
            "no measure with id 2025"
        );
        // A name two measures share (only an old file can have one).
        dup.id = MeasureId(8);
        dup.name = Name("Price".into());
        m.measures.insert(dup.id, dup.clone());
        assert_eq!(
            resolve_measure(&m, "Price").unwrap_err(),
            "2 measures are named 'Price' (ids 8, 100): give the id"
        );
        for id in 20..30 {
            dup.id = MeasureId(id);
            dup.name = Name(format!("M{id}"));
            m.add_measure(dup.clone());
        }
        assert!(resolve_measure(&m, "Zzz").unwrap_err().ends_with(", …"));
        assert_eq!(
            resolve_measure(&Model::new(), "Price").unwrap_err(),
            "no measure named 'Price': the model has no measures"
        );
    }

    /// A forgotten `--at` used to report success and write a cell at the EMPTY
    /// coordinate, so a measure declared over `Product` gained a dimensionless
    /// cell that then evaluated to nothing. Stray tokens are now rejected, and
    /// the message points at the flag the user meant.
    #[test]
    fn stray_coordinate_argument_is_rejected_not_ignored() {
        let err = parse_at_flag(&["Product=A".to_string()]).unwrap_err();
        assert!(err.contains("--at Product=A"), "unhelpful message: {err}");

        // A non-pair stray token is still an error, just without the hint.
        assert!(parse_at_flag(&["junk".to_string()]).is_err());

        // Trailing junk after a valid --at is also caught.
        assert!(parse_at_flag(&[
            "--at".to_string(),
            "Product=A".to_string(),
            "leftover".to_string(),
        ])
        .is_err());

        // No arguments at all remains legal: a scalar measure has no coordinate.
        assert_eq!(parse_at_flag(&[]).unwrap(), Vec::new());

        // And the normal form still parses.
        assert_eq!(
            parse_at_flag(&["--at".to_string(), "Product=A".to_string()]).unwrap(),
            vec![("Product".to_string(), "A".to_string())]
        );
    }

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    fn tp() -> Vec<(String, String)> {
        vec![
            ("Time".to_string(), "Q1".to_string()),
            ("Product".to_string(), "Widget".to_string()),
        ]
    }

    #[test]
    fn at_flag_accepts_comma_repeated_and_space_separated_forms() {
        for form in [
            "--at Time=Q1,Product=Widget",
            "--at Time=Q1 --at Product=Widget",
            "--at Time=Q1 Product=Widget",
        ] {
            assert_eq!(parse_at_flag(&args(form)).unwrap(), tp(), "form: {form}");
        }
    }

    #[test]
    fn at_flag_rejects_duplicate_category() {
        for form in [
            "--at Time=Q1,Time=Q2",
            "--at Time=Q1 --at Time=Q2",
            "--at Time=Q1 Time=Q2",
        ] {
            let err = parse_at_flag(&args(form)).unwrap_err();
            assert!(err.contains("'Time' more than once"), "{form}: {err}");
        }
    }

    #[test]
    fn at_flag_still_rejects_garbage() {
        // Non-pair token after the pairs, bare --at, --at followed by a flag.
        for form in [
            "--at Time=Q1 junk",
            "--at Time=Q1 Product=Widget junk",
            "--at",
            "--at Time=Q1 --at",
            "--at --at Time=Q1",
            "--at Time=Q1 --bogus",
            "junk --at Time=Q1",
        ] {
            assert!(parse_at_flag(&args(form)).is_err(), "accepted: {form}");
        }
    }

    /// `--at` naming the wrong dimensions used to save a cell the measure has no
    /// cell for: it reported success, then evaluated to nothing because the
    /// engine joins on the DECLARED dimensions.
    #[test]
    fn coordinate_must_match_the_measures_declared_dimensions() {
        let model = stream_test_model();
        let price = MeasureId(100); // declared over Product only

        // Correct: exactly the declared dimensions.
        let ok = resolve_coord(
            &model,
            price,
            &[("Product".to_string(), "WidgetA".to_string())],
        );
        assert!(ok.is_ok(), "valid coordinate rejected: {ok:?}");

        // Empty when a dimension is required.
        let err = resolve_coord(&model, price, &[]).unwrap_err();
        assert!(err.contains("missing Product"), "got: {err}");

        // A category that is not one of its dimensions.
        let err =
            resolve_coord(&model, price, &[("Time".to_string(), "2025".to_string())]).unwrap_err();
        assert!(err.contains("not a dimension"), "got: {err}");

        // A measure that never declared its dimensions accepts any coordinate:
        // they are inferred from use, so there is nothing to validate against.
        let undeclared = MeasureId(900);
        let mut m2 = model.clone();
        m2.add_measure(Measure {
            id: undeclared,
            name: Name("Undeclared".into()),
            value_type: ValueType::Number,
            categories: vec![],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        assert!(
            resolve_coord(
                &m2,
                undeclared,
                &[("Product".to_string(), "WidgetA".to_string())]
            )
            .is_ok(),
            "an undeclared measure must still accept a coordinate"
        );
    }

    fn sql_of(path: &str, sql: &str) {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(sql)
            .unwrap();
    }

    fn cell(db: &str, mid: u32, cat: u32, item: u32) -> Option<Value> {
        let model = Store::open(db).unwrap().load_model().unwrap();
        let coord = Coordinate::from_pairs([(CategoryId(cat), ItemId(item))]);
        model.input(MeasureId(mid), &coord).cloned()
    }

    /// Whether a `Restricted` Python body can run here (python3 + a working
    /// `bwrap`); see `tests/commands.rs`.
    fn python_sandbox() -> bool {
        use improv_core_model::{ExternalFn, Language, ValueType};
        let probe = ExternalFn {
            name: "probe".into(),
            language: Language::Python,
            body: "result = 1".into(),
            arg_types: vec![],
            return_type: ValueType::Number,
            pure: true,
        };
        let ok = improv_extfn::eval(&probe, &[], std::time::Duration::from_secs(5)).is_ok();
        if !ok {
            println!("skipped: python3 cannot run in the extfn sandbox here");
        }
        ok
    }

    /// A store with SQL measure 400 `Rev` (interval:60) over Region{A} and the
    /// CALL measure 200 `D = dbl(Rev)` (on-load). Returns (db, source, A's id).
    fn serve_fixture(db: &str, src: &str) -> u32 {
        sql_of(
            src,
            "CREATE TABLE sales(p TEXT, r REAL); INSERT INTO sales VALUES ('A', 1.0);",
        );
        run_args(&s(&["init", db])).unwrap();
        run_args(&s(&[
            "import-sql",
            db,
            src,
            "400",
            "Rev",
            "SELECT p,r FROM sales",
            "r",
            "p:6:Region",
            "--refresh",
            "interval:60",
        ]))
        .unwrap();
        run_args(&s(&[
            "register-ext",
            db,
            "dbl",
            "1",
            "result = args[0] * 2",
        ]))
        .unwrap();
        run_args(&s(&[
            "define",
            db,
            "200",
            "D = CALL(dbl, Rev)",
            "--refresh",
            "on-load",
        ]))
        .unwrap();
        let model = Store::open(db).unwrap().load_model().unwrap();
        model.items.values().find(|i| i.name.0 == "A").unwrap().id.0
    }

    #[test]
    fn serve_refresh_tick_refreshes_only_due_measures() {
        if !python_sandbox() {
            return;
        }
        let db = tmp_db();
        let src = format!("{db}.src.sqlite");
        let (_g, _s) = (scopeguard(&db), scopeguard(&src));
        let a = serve_fixture(&db, &src);
        let mut last_run = HashMap::new();

        // t=0: both are due (never run); the CALL runs over Rev's cells.
        serve_refresh_tick(&db, Some(&src), 0, &mut last_run).unwrap();
        assert_eq!(
            last_run,
            HashMap::from([(MeasureId(200), 0), (MeasureId(400), 0)])
        );
        assert_eq!(cell(&db, 200, 6, a), Some(Value::Number(2.0)));

        sql_of(&src, "UPDATE sales SET r = 5.0;");
        // t=30: on-load already ran, the interval has not elapsed: nothing due.
        serve_refresh_tick(&db, Some(&src), 30, &mut last_run).unwrap();
        assert_eq!(cell(&db, 400, 6, a), Some(Value::Number(1.0)));
        // t=60 with no source: the due SQL measure is skipped, not recorded.
        serve_refresh_tick(&db, None, 60, &mut last_run).unwrap();
        assert_eq!(last_run[&MeasureId(400)], 0);
        assert_eq!(cell(&db, 400, 6, a), Some(Value::Number(1.0)));
        // t=60 with the source: refreshed.
        serve_refresh_tick(&db, Some(&src), 60, &mut last_run).unwrap();
        assert_eq!(last_run[&MeasureId(400)], 60);
        assert_eq!(cell(&db, 400, 6, a), Some(Value::Number(5.0)));
    }

    /// A failure of one measure (its source, its function, its save) is not
    /// one of the tick; a store or a source that cannot be opened is.
    #[test]
    fn serve_refresh_tick_reports_every_failure() {
        let db = tmp_db();
        let src = format!("{db}.src.sqlite");
        let empty = format!("{db}.empty.sqlite");
        let (_g, _s, _e) = (scopeguard(&db), scopeguard(&src), scopeguard(&empty));
        let a = serve_fixture(&db, &src);
        let only_sql_due = || HashMap::from([(MeasureId(200), 0)]);

        // Unopenable source.
        let e = serve_refresh_tick(
            &db,
            Some("/nonexistent-improv-dir/s.db"),
            0,
            &mut HashMap::new(),
        );
        assert!(e.is_err());
        // Source without the table: the SQL refresh fails.
        sql_of(&empty, "");
        let mut last_run = only_sql_due();
        serve_refresh_tick(&db, Some(&empty), 0, &mut last_run).unwrap();
        assert_eq!(last_run, only_sql_due(), "400 stays due");
        // The CALL fails once its function's arity no longer matches.
        run_args(&s(&["register-ext", &db, "dbl", "2", "result = 0"])).unwrap();
        let mut last_run = HashMap::new();
        serve_refresh_tick(&db, None, 0, &mut last_run).unwrap();
        assert!(last_run.is_empty(), "200 stays due");

        // Save failure: new source data, but every new datom is blocked.
        sql_of(&src, "UPDATE sales SET r = 7.0;");
        sql_of(
            &db,
            "CREATE TRIGGER t BEFORE INSERT ON datoms \
             WHEN NEW.a <> (SELECT e FROM idents WHERE v = ':db/txInstant') \
             BEGIN SELECT RAISE(ABORT, 'blocked'); END;",
        );
        let mut last_run = only_sql_due();
        serve_refresh_tick(&db, Some(&src), 0, &mut last_run).unwrap();
        assert_eq!(last_run, only_sql_due());
        assert_eq!(cell(&db, 400, 6, a), Some(Value::Number(1.0)));
        // Load failure: corrupt the stored external-functions JSON.
        sql_of(
            &db,
            "UPDATE datoms SET v = 'not json' \
             WHERE a = (SELECT e FROM idents WHERE v = ':meta/external-fns');",
        );
        let e = serve_refresh_tick(&db, None, 0, &mut HashMap::new()).unwrap_err();
        assert!(e.contains("serialization"), "{e}");
    }

    #[test]
    fn names_fall_back_to_ids_when_absent_from_the_model() {
        let empty = Model::new();
        assert_eq!(render_coord_key(&empty, &[(7, 8), (9, 1)]), "7=8, 9=1");
        let coord = Coordinate::from_pairs([(CategoryId(7), ItemId(8))]);
        assert_eq!(fmt_coord(&empty, &coord), "7=8");

        let mut m = stream_test_model();
        m.set_input(MeasureId(5), coord, Value::Enum(3));
        assert!(input_lines(&m).contains(&"5::{7=8} = Enum(3)".to_string()));

        // A declared dimension the model has no category for is named by id.
        m.add_measure(Measure {
            id: MeasureId(901),
            name: Name("Ghost".into()),
            value_type: ValueType::Number,
            categories: vec![CategoryId(99)],
            kind: MeasureKind::Input,
            description: None,
            format: None,
        });
        let err = resolve_coord(&m, MeasureId(901), &[]).unwrap_err();
        assert!(err.contains("missing category 99"), "{err}");
        // An unknown measure has no declared dimensions to check against.
        let pairs = [("Product".to_string(), "WidgetA".to_string())];
        assert!(resolve_coord(&m, MeasureId(12345), &pairs).is_ok());
    }

    #[test]
    fn parse_value_rejects_types_the_cli_cannot_set() {
        let e = parse_value("1", ValueType::DateTime).unwrap_err();
        assert!(e.contains("cannot set a DateTime measure"), "{e}");
        assert_eq!(fmt_value(&Value::Boolean(false)), "false");
    }

    /// One measure that cannot be refreshed (a NULL in its source) is logged
    /// and tried again on the next tick; the others are refreshed and saved.
    #[test]
    fn serve_refresh_goes_on_past_a_measure_that_fails() {
        let db = tmp_db();
        let src = format!("{db}.src.sqlite");
        let (_g, _s) = (scopeguard(&db), scopeguard(&src));
        sql_of(
            &src,
            "CREATE TABLE a(p TEXT, v REAL); INSERT INTO a VALUES ('X', 1);
             CREATE TABLE b(p TEXT, v REAL); INSERT INTO b VALUES ('X', 1);",
        );
        run_args(&s(&["init", &db])).unwrap();
        for (id, t) in [("401", "a"), ("402", "b")] {
            let q = format!("SELECT p, v FROM {t}");
            run_args(&s(&[
                "import-sql",
                &db,
                &src,
                id,
                t,
                &q,
                "v",
                "p:7:P",
                "--refresh",
                "interval:60",
            ]))
            .unwrap();
        }
        let model = Store::open(&db).unwrap().load_model().unwrap();
        let x = model.items.values().find(|i| i.name.0 == "X").unwrap().id.0;
        sql_of(&src, "UPDATE a SET v = NULL; UPDATE b SET v = 9;");
        let mut last_run = HashMap::new();
        serve_refresh_tick(&db, Some(&src), 0, &mut last_run).unwrap();
        assert_eq!(cell(&db, 401, 7, x), Some(Value::Number(1.0)));
        assert_eq!(cell(&db, 402, 7, x), Some(Value::Number(9.0)));
        assert_eq!(last_run, HashMap::from([(MeasureId(402), 0)]));
        // The row is mended: the next tick has it.
        sql_of(&src, "UPDATE a SET v = 5;");
        serve_refresh_tick(&db, Some(&src), 5, &mut last_run).unwrap();
        assert_eq!(cell(&db, 401, 7, x), Some(Value::Number(5.0)));
    }
}
