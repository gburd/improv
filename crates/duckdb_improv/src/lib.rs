//! `improv` as a DuckDB loadable extension: Improv's formula language and
//! multidimensional models over DuckDB data.
//!
//!   - `improv_calc(formula [, inputs])`      scalar -> DOUBLE
//!   - `improv_calc_text(formula [, inputs])` scalar -> VARCHAR
//!   - `improv_functions([query := ...])`     table: the built-in functions
//!   - `improv(source, model)`                table: one row per derived cell
//!
//! The logic lives in `improv_duckdb_model`; this crate moves values across
//! the C API. `improv(...)` reads its source with SQL at bind time, on a pool
//! of connections cloned from the one DuckDB hands the entrypoint
//! (`IMPROV_DUCKDB_POOL`, default one per core, 2 to 8). Each database that
//! loads the extension has its own pool.
//!
//! EXTENSION-ONLY: the `loadable-extension` feature replaces the DuckDB C API
//! with the function pointers DuckDB passes in; a normal client
//! `Connection::open` here panics with "API not initialized".

use std::cell::Cell;
use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::CString;
use std::fmt::Write as _;
use std::ops::Deref;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};

use duckdb::core::{DataChunkHandle, Inserter, LogicalTypeHandle, LogicalTypeId};
use duckdb::ffi::{self, duckdb_string_t};
use duckdb::types::{DuckString, ValueRef};
use duckdb::vscalar::{ScalarFunctionSignature, VScalar};
use duckdb::vtab::{arrow::WritableVector, BindInfo, InitInfo, TableFunctionInfo, VTab, Value};
use duckdb::{duckdb_entrypoint_c_api, Connection, Result};
use improv_duckdb_model::calc::{self, Cache};
use improv_duckdb_model::{self as dm, CellValue, ValueType};

type BoxErr = Box<dyn Error>;

// ---------------------------------------------------------------------------
// Connections.
// ---------------------------------------------------------------------------

/// The extension's connections to one database, all made in the entrypoint:
/// the database handle DuckDB passes it is only valid during that call, and
/// the C API has no way to connect later. An `improv(...)` leases one for as
/// long as it reads its source.
///
/// A connection keeps its database open, and these live as long as the
/// database does, so with any of them a database is never closed: its file
/// stays locked, and its WAL is not folded in, until the process ends. A
/// pool of 0 avoids that, for a user who does not need `improv(...)`.
struct Pool {
    size: usize,
    state: Mutex<PoolState>,
    returned: Condvar,
}

struct PoolState {
    free: Vec<Connection>,
    /// Leases held by threads that are waiting for one more.
    blocked: usize,
}

thread_local! {
    /// The leases this thread holds. DuckDB binds a query on the thread that
    /// runs it, so an `improv(...)` in the source of another one (a view, a
    /// subquery) is called on that one's thread, while it holds its lease.
    static HELD: Cell<usize> = const { Cell::new(0) };
}

/// Connections to open: `IMPROV_DUCKDB_POOL`, else one per core, at least the
/// two that a model over another model needs and at most 8.
fn pool_size() -> usize {
    std::env::var("IMPROV_DUCKDB_POOL")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 8)))
}

/// A leased connection; dropping it returns the connection to its pool.
struct Lease<'a> {
    pool: &'a Pool,
    /// `None` only while dropping.
    conn: Option<Connection>,
}

impl Deref for Lease<'_> {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        self.conn.as_ref().expect("leased until dropped")
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        self.pool.lock().free.extend(self.conn.take());
        HELD.set(HELD.get() - 1);
        self.pool.returned.notify_all();
    }
}

impl Pool {
    /// A pool of [`pool_size`] connections to `con`'s database.
    fn open(con: &Connection) -> Result<Pool> {
        let size = pool_size();
        let free = (0..size).map(|_| con.try_clone()).collect::<Result<_>>()?;
        Ok(Pool {
            size,
            state: Mutex::new(PoolState { free, blocked: 0 }),
            returned: Condvar::new(),
        })
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A free connection, waiting for one if all are leased. When every lease
    /// is held by a thread that waits here too, none can come back, so that
    /// is an error.
    fn lease(&self) -> Result<Lease<'_>, BoxErr> {
        if self.size == 0 {
            return Err(
                "improv: IMPROV_DUCKDB_POOL is 0, which leaves improv(source, model) no \
                 connection to read its source with; unset it before LOAD improv"
                    .into(),
            );
        }
        let held = HELD.get();
        let mut state = self.lock();
        loop {
            // A call inside another one goes first: only when it is done do
            // the connections it holds come back.
            let mine = held > 0 || state.blocked == 0;
            if let Some(c) = mine.then(|| state.free.pop()).flatten() {
                HELD.set(held + 1);
                return Ok(Lease {
                    pool: self,
                    conn: Some(c),
                });
            }
            if state.blocked + held == self.size {
                return Err(format!(
                    "improv: a source that uses improv() itself needs one more connection for \
                     each level, and all {} are held by calls that wait for one; set the \
                     environment variable IMPROV_DUCKDB_POOL to a larger number before LOAD improv",
                    self.size
                )
                .into());
            }
            state.blocked += held;
            state = self
                .returned
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
            state.blocked -= held;
        }
    }
}

// ---------------------------------------------------------------------------
// Shared plumbing.
// ---------------------------------------------------------------------------

fn varchar() -> LogicalTypeHandle {
    LogicalTypeId::Varchar.into()
}

fn double() -> LogicalTypeHandle {
    LogicalTypeId::Double.into()
}

/// Row `i` of VARCHAR column `col`; `None` if NULL.
fn str_arg(input: &DataChunkHandle, col: usize, i: usize) -> Option<String> {
    let v = input.flat_vector(col);
    if v.row_is_null(i as u64) {
        return None;
    }
    // SAFETY: column `col` is VARCHAR (every signature below) with
    // `input.len()` rows, and `i < input.len()`.
    let mut s = unsafe { v.as_slice_with_len::<duckdb_string_t>(input.len()) }[i];
    Some(DuckString::new(&mut s).as_str().to_string())
}

/// A VARCHAR bind parameter; `None` if SQL NULL.
fn param(bind: &BindInfo, i: u64) -> Option<String> {
    let v = bind.get_parameter(i);
    (!v.is_null()).then(|| v.to_string())
}

/// DuckDB's STANDARD_VECTOR_SIZE: the output chunk's capacity.
const VECTOR_SIZE: usize = 2048;

/// A table function's cursor over its materialized rows.
struct Cursor(Mutex<usize>);

impl Cursor {
    /// The next batch `start..end` (empty when done), advancing past it.
    fn next(&self, total: usize) -> std::ops::Range<usize> {
        let mut c = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let start = *c;
        *c = total.min(start + VECTOR_SIZE);
        start..*c
    }
}

/// One scan thread: the rows are materialized at bind time and a single
/// cursor streams them.
fn init_cursor(info: &InitInfo) -> Result<Cursor, BoxErr> {
    info.set_max_threads(1);
    Ok(Cursor(Mutex::new(0)))
}

/// Write `v` (or NULL) at `row` of output column `col`.
fn put_str(output: &DataChunkHandle, col: usize, row: usize, v: Option<&str>) {
    let mut vec = output.flat_vector(col);
    match v {
        Some(s) => vec.insert(row, s),
        None => vec.set_null(row),
    }
}

// ---------------------------------------------------------------------------
// improv_calc / improv_calc_text.
// ---------------------------------------------------------------------------

/// Compiled formulas, shared by every thread and both scalar functions.
static CACHE: OnceLock<Cache> = OnceLock::new();

fn cache() -> &'static Cache {
    CACHE.get_or_init(Cache::default)
}

/// Pass each row's value to `put`. A NULL argument gives NULL, as the
/// functions are registered: DuckDB plans joins on it. A formula that does
/// not compile, or inputs that are not JSON, fail the query.
fn calc_rows(
    input: &DataChunkHandle,
    mut put: impl FnMut(usize, Option<CellValue>),
) -> Result<(), BoxErr> {
    let has_inputs = input.num_columns() > 1;
    for i in 0..input.len() {
        let inputs = has_inputs.then(|| str_arg(input, 1, i));
        let value = match (str_arg(input, 0, i), inputs) {
            (None, _) | (_, Some(None)) => None,
            (Some(formula), inputs) => cache().calc(&formula, inputs.flatten().as_deref())?,
        };
        put(i, value);
    }
    Ok(())
}

fn calc_signatures(ret: LogicalTypeId) -> Vec<ScalarFunctionSignature> {
    vec![
        ScalarFunctionSignature::exact(vec![varchar()], ret.into()),
        ScalarFunctionSignature::exact(vec![varchar(), varchar()], ret.into()),
    ]
}

struct ImprovCalc;

impl VScalar for ImprovCalc {
    type State = ();

    fn invoke(
        _: &(),
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), BoxErr> {
        let mut out = output.flat_vector();
        let mut values = vec![0f64; input.len()];
        calc_rows(input, |i, v| match v.as_ref().and_then(calc::number) {
            Some(n) => values[i] = n,
            None => out.set_null(i),
        })?;
        // SAFETY: the output is a DOUBLE vector with room for `input.len()`.
        unsafe { out.as_mut_slice_with_len::<f64>(values.len()) }
            .iter_mut()
            .zip(&values)
            .for_each(|(o, v)| *o = *v);
        Ok(())
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        calc_signatures(LogicalTypeId::Double)
    }
}

struct ImprovCalcText;

impl VScalar for ImprovCalcText {
    type State = ();

    fn invoke(
        _: &(),
        input: &mut DataChunkHandle,
        output: &mut dyn WritableVector,
    ) -> Result<(), BoxErr> {
        let mut out = output.flat_vector();
        calc_rows(input, |i, v| match v {
            Some(v) => out.insert(i, v.to_string().as_str()),
            None => out.set_null(i),
        })
    }

    fn signatures() -> Vec<ScalarFunctionSignature> {
        calc_signatures(LogicalTypeId::Varchar)
    }
}

// ---------------------------------------------------------------------------
// improv_functions([query := ...]).
// ---------------------------------------------------------------------------

struct FunctionsBind(Vec<dm::FunctionRow>);

const FUNCTION_COLUMNS: [&str; 6] = [
    "name",
    "category",
    "signature",
    "returns",
    "description",
    "aliases",
];

fn functions_bind(bind: &BindInfo, query: Option<&str>) -> FunctionsBind {
    for c in FUNCTION_COLUMNS {
        bind.add_result_column(c, varchar());
    }
    FunctionsBind(dm::function_rows(query))
}

fn functions_func(
    rows: &[dm::FunctionRow],
    cursor: &Cursor,
    output: &mut DataChunkHandle,
) -> Result<(), BoxErr> {
    let range = cursor.next(rows.len());
    for (r, f) in rows[range.clone()].iter().enumerate() {
        put_str(output, 0, r, Some(f.name));
        put_str(output, 1, r, Some(f.category));
        put_str(output, 2, r, Some(&f.signature));
        put_str(output, 3, r, Some(f.returns));
        put_str(output, 4, r, Some(f.description));
        put_str(output, 5, r, f.aliases.as_deref());
    }
    output.set_len(range.len());
    Ok(())
}

struct ImprovFunctions;

impl VTab for ImprovFunctions {
    type InitData = Cursor;
    type BindData = FunctionsBind;

    /// `improv_functions(query := 'pmt')` filters by `functions::search`
    /// (best match first). The C API registers one table function per
    /// name, so the filter is a named parameter, not an overload.
    fn bind(bind: &BindInfo) -> Result<FunctionsBind, BoxErr> {
        let query = bind
            .get_named_parameter("query")
            .filter(|v| !v.is_null())
            .map(|v| v.to_string());
        Ok(functions_bind(bind, query.as_deref()))
    }

    fn init(info: &InitInfo) -> Result<Cursor, BoxErr> {
        init_cursor(info)
    }

    fn func(func: &TableFunctionInfo<Self>, output: &mut DataChunkHandle) -> Result<(), BoxErr> {
        functions_func(&func.get_bind_data().0, func.get_init_data(), output)
    }

    fn named_parameters() -> Option<Vec<(String, LogicalTypeHandle)>> {
        Some(vec![("query".into(), varchar())])
    }
}

// ---------------------------------------------------------------------------
// improv(source, model).
// ---------------------------------------------------------------------------

/// The settings a session can have for itself that change what a query over
/// the same data returns: which table a bare name means, which file a
/// relative path means, which day a `TIMESTAMPTZ` falls on, and division.
const SESSION_SETTINGS: [&std::ffi::CStr; 6] = [
    c"search_path",
    c"file_search_path",
    c"TimeZone",
    c"Calendar",
    c"integer_division",
    c"ieee_floating_point_ops",
];

/// The session that calls `improv(...)`, as far as the C API shows it while
/// the call is bound.
struct Session(ffi::duckdb_client_context);

impl Session {
    fn of(bind: &BindInfo) -> Session {
        // `BindInfo` keeps the C handle to itself; it is the struct's only field.
        const _: () = assert!(size_of::<BindInfo>() == size_of::<ffi::duckdb_bind_info>());
        let mut context = std::ptr::null_mut();
        // SAFETY: the handle is valid during the bind, and so is the context.
        unsafe {
            let info = *std::ptr::from_ref(bind).cast::<ffi::duckdb_bind_info>();
            ffi::duckdb_table_function_get_client_context(info, &mut context);
        }
        Session(context)
    }

    /// The `SET` statements that give another connection this session's
    /// [`SESSION_SETTINGS`]. One this DuckDB does not know is left out
    /// (`TimeZone` and `Calendar` come with the ICU extension).
    fn settings(&self) -> String {
        let mut sql = String::new();
        for name in SESSION_SETTINGS {
            // SAFETY: the context is valid, and `Value` frees the value.
            unsafe {
                let value = ffi::duckdb_client_context_get_config_option(
                    self.0,
                    name.as_ptr(),
                    std::ptr::null_mut(),
                );
                if !value.is_null() {
                    let value = Value::from(value).to_string().replace('\'', "''");
                    sql += &format!("SET {} = '{value}';", name.to_string_lossy());
                }
            }
        }
        sql
    }

    /// Those of `names` that are a `TEMP` table or view of this session, which
    /// no other connection can read. The C API cannot list them.
    fn temp_names(&self, names: BTreeSet<&str>) -> Result<Vec<String>, BoxErr> {
        // SAFETY: the context is valid and in a transaction (a bind always is),
        // and each handle is destroyed after its last use.
        unsafe {
            let mut temp = ffi::duckdb_client_context_get_catalog(self.0, c"temp".as_ptr());
            if temp.is_null() {
                return Err("improv: cannot look up the session's TEMP tables".into());
            }
            let is_temp = |name: &&str| {
                let Ok(name) = CString::new(*name) else {
                    return false;
                };
                // Tables and views share one namespace, so this finds both.
                let mut entry = ffi::duckdb_catalog_get_entry(
                    temp,
                    self.0,
                    ffi::duckdb_catalog_entry_type_DUCKDB_CATALOG_ENTRY_TYPE_TABLE,
                    c"main".as_ptr(),
                    name.as_ptr(),
                );
                let found = !entry.is_null();
                ffi::duckdb_destroy_catalog_entry(&mut entry);
                found
            };
            let found = names.into_iter().filter(is_temp).map(str::to_string);
            let found = found.collect();
            ffi::duckdb_destroy_catalog(&mut temp);
            Ok(found)
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: made by `of`, and destroyed once.
        unsafe { ffi::duckdb_destroy_client_context(&mut self.0) }
    }
}

/// Run `sql` on `c` and map each row.
fn query<T>(
    c: &Connection,
    sql: &str,
    mut f: impl FnMut(&duckdb::Row<'_>) -> Result<T, BoxErr>,
) -> Result<Vec<T>, BoxErr> {
    let mut stmt = c.prepare(sql)?;
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(f(row)?);
    }
    // Growth by doubling leaves up to half of a 2.5M-row read unused.
    out.shrink_to_fit();
    Ok(out)
}

/// Column `i` of `row` as text; `None` if NULL.
fn text_at(row: &duckdb::Row<'_>, i: usize) -> Result<Option<String>, BoxErr> {
    Ok(row.get::<_, Option<String>>(i)?)
}

/// Column `i` of `row` as an input value of type `vt` (the input SQL cast
/// it: DOUBLE, BOOLEAN or VARCHAR).
fn value_at(row: &duckdb::Row<'_>, i: usize, vt: ValueType) -> Result<Option<CellValue>, BoxErr> {
    Ok(match (vt, row.get_ref(i)?) {
        (_, ValueRef::Null) => None,
        (ValueType::Boolean, _) => Some(CellValue::Bool(row.get::<_, bool>(i)?)),
        (ValueType::Text, _) => text_at(row, i)?.map(CellValue::Text),
        (_, _) => Some(CellValue::num(row.get::<_, f64>(i)?)),
    })
}

/// The source's columns; an error if the source is not one table or query, or
/// uses one of `temp`, the calling session's `TEMP` tables: this connection
/// cannot read those, and must not read a regular table of the same name. The
/// traps stay until the transaction ends, so no later read can either.
fn describe(c: &Connection, source: &str, temp: &[String]) -> Result<Vec<dm::Column>, BoxErr> {
    let run = |sql: String| {
        c.execute_batch(&dm::traps_sql(temp))?;
        query(c, &sql, |r| {
            Ok(dm::Column {
                name: r.get(0)?,
                ty: r.get(1)?,
            })
        })
    };
    let columns = match run(dm::describe_sql(source)) {
        Err(e) if dm::needs_pivot_sql(&e.to_string()) => {
            // The error ended the caller's transaction, and the traps with it.
            c.execute_batch("ROLLBACK; BEGIN TRANSACTION")?;
            run(dm::describe_pivot_sql(source))
        }
        columns => columns,
    };
    columns.map_err(|e| match dm::trapped(temp, &e.to_string()) {
        Some(name) => format!(
            "{name:?} is a TEMP table or view, which only the connection that made it can read; \
             copy it into a regular table with another name and use that"
        )
        .into(),
        None => e,
    })
}

struct ModelBind {
    ncats: usize,
    cells: dm::Cells,
}

/// Read the source and evaluate the model at bind time (the columns depend
/// on the spec). The cells stay in the engine's form; `func` writes each
/// chunk's rows from them, so no row is materialized beyond its chunk.
/// `session` is the caller's: the source means what it means there, or is an
/// error.
fn evaluate(
    pool: &Pool,
    session: &Session,
    source: &str,
    model: &str,
) -> Result<(dm::Spec, dm::Cells), BoxErr> {
    let spec = dm::parse_spec(model)?;
    let lease = pool.lease()?;
    lease
        .execute_batch(&session.settings())
        .map_err(|e| format!("improv: cannot take over the session's settings: {e}"))?;
    // One transaction, so every read below sees the same version of the
    // source. Dropping it rolls back.
    let c = lease.unchecked_transaction()?;
    let mut texts = query(&c, dm::NAMES_SQL, |r| Ok(r.get::<_, String>(0)?)).map_err(|e| {
        format!(
            "improv: cannot check the source for TEMP tables, because listing the tables \
             failed; if an attached database does not answer, DETACH it: {e}"
        )
    })?;
    texts.push(source.to_string());
    let temp = session.temp_names(texts.iter().flat_map(|t| dm::possible_names(t)).collect())?;
    let columns = describe(&c, source, &temp)
        .map_err(|e| format!("improv: cannot read source {source:?}: {e}"))?;
    let bound = dm::bind(&spec, &columns)?;
    let at = |line: usize, name: &str, e: BoxErr| dm::Error::Line {
        line,
        message: format!("{name}: {e}"),
    };
    let items = bound
        .dims
        .iter()
        .zip(&spec.categories)
        .map(|(d, cat)| {
            query(&c, &dm::items_sql(source, d), |r| {
                Ok(text_at(r, 0)?.unwrap_or_default())
            })
            .map_err(|e| at(cat.line, &cat.name, e))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let ndims = bound.dims.len();
    let mut facts = Vec::with_capacity(bound.inputs.len());
    for (i, (_, vt)) in bound.inputs.iter().enumerate() {
        let sql = dm::input_sql(source, &spec, &bound, i)?;
        let rows = query(&c, &sql, |r| {
            let dims = (0..ndims)
                .map(|d| text_at(r, d))
                .collect::<Result<_, _>>()?;
            Ok((dims, value_at(r, ndims, *vt)?))
        });
        let input = &spec.inputs[i];
        facts.push(rows.map_err(|e| at(input.line, &input.name, e))?);
    }
    drop(c);
    drop(lease);
    let cells = dm::cells(&spec, &bound, &items, facts)?;
    Ok((spec, cells))
}

struct ImprovModel;

impl VTab for ImprovModel {
    type InitData = Cursor;
    type BindData = ModelBind;

    fn bind(bind: &BindInfo) -> Result<ModelBind, BoxErr> {
        let source = param(bind, 0).ok_or("improv: source must not be NULL")?;
        let model = param(bind, 1).ok_or("improv: model must not be NULL")?;
        // SAFETY: the entrypoint registers `improv` with an `Arc<Pool>`.
        let pool = unsafe { &*bind.get_extra_info::<Arc<Pool>>() };
        let (spec, cells) = evaluate(pool, &Session::of(bind), &source, &model)?;
        bind.add_result_column("measure", varchar());
        for c in &spec.categories {
            bind.add_result_column(&c.name, varchar());
        }
        bind.add_result_column("value", double());
        bind.add_result_column("value_text", varchar());
        bind.set_cardinality(cells.len() as u64, true);
        Ok(ModelBind {
            ncats: spec.categories.len(),
            cells,
        })
    }

    fn init(info: &InitInfo) -> Result<Cursor, BoxErr> {
        init_cursor(info)
    }

    fn func(func: &TableFunctionInfo<Self>, output: &mut DataChunkHandle) -> Result<(), BoxErr> {
        let b = func.get_bind_data();
        let range = func.get_init_data().next(b.cells.len());
        let mut values = output.flat_vector(b.ncats + 1);
        let mut text = String::new();
        for (r, row) in b.cells.range(range.clone()).enumerate() {
            put_str(output, 0, r, Some(row.measure));
            for c in 0..b.ncats {
                put_str(output, c + 1, r, row.dim(c));
            }
            match calc::number(row.value) {
                // SAFETY: column ncats + 1 is DOUBLE, `r` < VECTOR_SIZE.
                Some(v) => unsafe { values.as_mut_slice::<f64>()[r] = v },
                None => values.set_null(r),
            }
            text.clear();
            write!(text, "{}", row.value)?;
            put_str(output, b.ncats + 2, r, Some(&text));
        }
        output.set_len(range.len());
        Ok(())
    }

    fn parameters() -> Option<Vec<LogicalTypeHandle>> {
        Some(vec![varchar(), varchar()]) // source, model
    }
}

#[duckdb_entrypoint_c_api]
pub unsafe fn extension_entrypoint(con: Connection) -> Result<(), Box<dyn Error>> {
    con.register_scalar_function::<ImprovCalc>("improv_calc")?;
    con.register_scalar_function::<ImprovCalcText>("improv_calc_text")?;
    con.register_table_function::<ImprovFunctions>("improv_functions")?;
    let pool = Arc::new(Pool::open(&con)?);
    con.register_table_function_with_extra_info::<ImprovModel, _>("improv", &pool)?;
    Ok(())
}
