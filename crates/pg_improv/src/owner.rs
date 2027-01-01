//! Each model acts as its owner (`improv.model.owner`, the role that called
//! `create_model`): every read of its bound tables and every write of its
//! result tables runs as that role, so row-level security and privileges
//! apply to a model exactly as they apply to its owner, whichever process
//! runs it: the logical sync worker (the bootstrap superuser), a writer's
//! trigger or commit, a `define` or a `recalc`. Its catalog rows
//! (`improv.*`) are read and written by whoever runs it, or, in a writer's
//! trigger or commit, by the bootstrap superuser ([`as_catalog`]): a writer
//! needs no privilege on `improv` to write a bound table. Row-level security
//! on the catalog (below) lets only a role that may act as the owner change
//! the model, so no one makes it read as the owner what they cannot.
//!
//! [`as_role`] switches with `SetUserIdAndSecContext`, as Postgres does for
//! work run on a table owner's behalf (`REFRESH MATERIALIZED VIEW`,
//! `ANALYZE`). `SET ROLE` would need the session user to be a member of the
//! owner: the worker's bootstrap superuser is, a writer firing a trigger is
//! not. `SECURITY_RESTRICTED_OPERATION` forbids `SET ROLE`, temporary
//! tables and other state that outlives the operation (cursors `WITH HOLD`,
//! `LISTEN`), so a function the owner controls (an RLS policy, a column
//! default) cannot take over the session it runs in, `search_path` is
//! pinned to `pg_catalog, pg_temp`, so no schema can shadow a name the
//! generated SQL uses, and `row_security` is pinned on, since with
//! it off (as pg_dump and pg_restore set it) a policy that applies to the
//! owner makes its reads fail instead of filtering them. [`STYLE`] is
//! pinned too, so a value has one text whoever writes it. All of it is
//! restored afterwards, on error too.

use pgrx::pg_sys::panic::{CaughtError, ErrorReport};
use pgrx::prelude::*;
use pgrx::PgLogLevel;

use super::Res;

/// The owner of model `mid`; `None` before `ALTER EXTENSION … UPDATE` to
/// 0.11.0 added the column, when a model acts as its caller (as before).
pub(crate) fn owner_of(mid: i64) -> Res<Option<pg_sys::Oid>> {
    // Through to_jsonb, so a catalog without the column reads NULL.
    // (Read-only SPI: `get_two` assigns an xid, which a standby refuses.)
    let (owner, exists) = Spi::connect(|c| {
        c.select(
            "SELECT o, EXISTS (SELECT 1 FROM pg_roles WHERE oid = o) \
             FROM (SELECT (to_jsonb(m) ->> 'owner')::regrole::oid AS o \
                   FROM improv.model m WHERE m.id = $1) s",
            None,
            &[mid.into()],
        )?
        .first()
        .get_two::<pg_sys::Oid, bool>()
    })?;
    match (owner, exists) {
        (Some(o), Some(false)) => Err(format!(
            "the owner of improv model {mid} (role oid {}) no longer exists: give the model \
             another (as a superuser) with UPDATE improv.model SET owner = '<role>' \
             WHERE id = {mid}",
            o.to_u32()
        )
        .into()),
        (o, _) => Ok(o),
    }
}

/// Run `f` as model `mid`'s owner.
pub(crate) fn as_owner<R>(mid: i64, f: impl FnOnce() -> Res<R>) -> Res<R> {
    as_role(owner_of(mid)?, f)
}

/// Run `f`, DDL on model `mid`'s results, as its owner, who owns them (a
/// member of it with SET but not INHERIT does not); a superuser runs it as
/// itself, so it may drop what is left of a model whose owner is gone.
pub(crate) fn as_results_owner<R>(mid: i64, f: impl FnOnce() -> Res<R>) -> Res<R> {
    // SAFETY: a plain read of the backend's current user's attributes.
    if unsafe { pg_sys::superuser() } {
        return f();
    }
    as_owner(mid, f)
}

/// Run `f` as the bootstrap superuser: catalog work only, never a read of
/// a bound table or a write of a result table.
pub(crate) fn as_catalog<R>(f: impl FnOnce() -> Res<R>) -> Res<R> {
    as_role(Some(pg_sys::BOOTSTRAP_SUPERUSERID.into()), f)
}

/// The settings a value's text depends on.  An item is named by the text of
/// its column (`day::text`), and a `date` or `timestamp` measure is read in
/// the session's time zone, so every session that reads a bound table must
/// use the same ones: the sync worker sets these for its whole session.
pub(crate) const STYLE: [(&std::ffi::CStr, &std::ffi::CStr); 5] = [
    (c"TimeZone", c"UTC"),
    (c"DateStyle", c"ISO"),
    (c"IntervalStyle", c"postgres"),
    (c"extra_float_digits", c"1"),
    (c"bytea_output", c"hex"),
];

/// Run `f` as `role` (as the current role when `None`), restricted, with
/// `search_path = pg_catalog, pg_temp`, `row_security = on` and [`STYLE`].
pub(crate) fn as_role<R>(role: Option<pg_sys::Oid>, f: impl FnOnce() -> Res<R>) -> Res<R> {
    let Some(role) = role else { return f() };
    let (mut saved, mut ctx) = (pg_sys::InvalidOid, 0);
    // SAFETY: reads and writes of the backend's identity and settings, on
    // the backend thread, in a live transaction; the `finally` restores both
    // on success and on error.
    let nest = unsafe {
        pg_sys::GetUserIdAndSecContext(&mut saved, &mut ctx);
        let nest = pg_sys::NewGUCNestLevel();
        let settings = [
            (c"search_path", c"pg_catalog, pg_temp"),
            (c"row_security", c"on"),
        ];
        for (name, value) in settings.into_iter().chain(STYLE) {
            pg_sys::set_config_option(
                name.as_ptr(),
                value.as_ptr(),
                pg_sys::GucContext::PGC_USERSET,
                pg_sys::GucSource::PGC_S_SESSION,
                pg_sys::GucAction::GUC_ACTION_SAVE,
                true,
                0,
                false,
            );
        }
        let restricted =
            pg_sys::SECURITY_LOCAL_USERID_CHANGE | pg_sys::SECURITY_RESTRICTED_OPERATION;
        pg_sys::SetUserIdAndSecContext(role, ctx | restricted as i32);
        nest
    };
    let f = std::panic::AssertUnwindSafe(f);
    PgTryBuilder::new(move || {
        // The whole wrapper, not its field: closures capture disjointly.
        let f = f;
        (f.0)()
    })
    .finally(move || {
        // SAFETY: undoes the switch above, innermost first.
        unsafe {
            pg_sys::AtEOXact_GUC(false, nest);
            pg_sys::SetUserIdAndSecContext(saved, ctx);
        }
    })
    .execute()
}

/// Run `f`, which works with a model owner's rights for a role that has
/// fewer.  A Postgres error in it can quote what that role may not read: a
/// CHECK or NOT NULL prints the whole row in its DETAIL, a failed cast the
/// value, and a constraint's name often a column's.  So the role gets
/// `failed` with the error's SQLSTATE and kind, and the server log the rest.
/// An `Err` of `f` is returned as it is: its text is the caller's to check.
/// What the owner's triggers and functions say meanwhile (RAISE NOTICE) can
/// quote it too: the role gets none of it, and the server log what
/// log_min_messages lets through, as always.
pub(crate) fn conceal<R>(failed: &str, f: impl FnOnce() -> Res<R>) -> Res<R> {
    let f = std::panic::AssertUnwindSafe(f);
    // client_min_messages would not do: INFO is sent whatever it says.
    // SAFETY: a backend global, read and set on the backend thread; the
    // `finally` below restores it on success and on error.
    let client = unsafe {
        let client = pg_sys::whereToSendOutput;
        pg_sys::whereToSendOutput = pg_sys::CommandDest::DestNone;
        client
    };
    let r = PgTryBuilder::new(move || {
        // The whole wrapper, not its field: closures capture disjointly.
        let f = f;
        Ok((f.0)().map_err(|e| e.to_string()))
    })
    .catch_others(|e| {
        Err(match e {
            CaughtError::PostgresError(r)
            | CaughtError::ErrorReport(r)
            | CaughtError::RustPanic { ereport: r, .. } => (
                r.sql_error_code(),
                r.message().to_string(),
                r.detail().unwrap_or_default().to_string(),
            ),
        })
    })
    // SAFETY: as above.
    .finally(move || unsafe { pg_sys::whereToSendOutput = client })
    .execute();
    let (code, message, detail) = match r {
        Ok(r) => return Ok(r?),
        Err(e) => e,
    };
    pgrx::ereport!(
        PgLogLevel::LOG_SERVER_ONLY,
        code,
        format!("pg_improv: {failed}: {message}"),
        detail
    );
    // ERRCODE_CHECK_VIOLATION as "check violation".
    let kind = format!("{code:?}")
        .trim_start_matches("ERRCODE_")
        .replace('_', " ")
        .to_lowercase();
    ErrorReport::new(
        code,
        format!("{failed} ({kind}): the server log has the details"),
        "improv",
    )
    .report(PgLogLevel::ERROR);
    unreachable!("an ERROR does not return")
}

/// Run `f`, which reads model `name`'s tables as `owner`, for the current
/// role.  One that may act as `owner` gets any error as it is; another one
/// (a writer of a bound table, a role access policies restrict) learns only
/// that it failed ([`conceal`]): the error can name an item, or quote a
/// value, of a table that role may not read.
pub(crate) fn hide_errors<R>(
    name: &str,
    owner: Option<pg_sys::Oid>,
    f: impl FnOnce() -> Res<R>,
) -> Res<R> {
    // SAFETY: a plain read of the backend's current user.
    if super::policy::may_act_as(unsafe { pg_sys::GetUserId() }, owner)? {
        return f();
    }
    let failed = format!("improv model {name:?} could not be computed from its tables");
    conceal(&failed, || {
        f().map_err(|e| {
            ErrorReport::new(
                PgSqlErrorCode::ERRCODE_DATA_EXCEPTION,
                e.to_string(),
                "improv",
            )
            .report(PgLogLevel::ERROR);
            unreachable!("an ERROR does not return")
        })
    })
}

extension_sql!(
    r#"
-- Who may act as a role: a superuser, or a member of it with the right to
-- SET ROLE to it (any member on PG 15), the rule ALTER TABLE ... OWNER TO
-- uses. A model reads its bound tables and writes its results as its
-- owner, so only those who may act as the owner may set it or change the
-- model: else anyone who may write the catalog could make a model read,
-- as a role that sees more, what they cannot read themselves.
CREATE FUNCTION improv.may_act_as(r pg_catalog.regrole) RETURNS boolean
LANGUAGE sql STABLE STRICT SET search_path = pg_catalog, pg_temp AS $$
SELECT pg_catalog.pg_has_role(CURRENT_USER, r::pg_catalog.oid,
  CASE WHEN pg_catalog.current_setting('server_version_num')::pg_catalog.int4
              OPERATOR(pg_catalog.>=) 160000 THEN 'SET' ELSE 'MEMBER' END)
$$;
-- A model's owner: set and changed only by those who may act as both the
-- current and the new owner. A pg_restore passes when its role may act as
-- each model's owner: a superuser, or the role owning them all.
CREATE FUNCTION improv.check_owner() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF TG_OP OPERATOR(pg_catalog.=) 'UPDATE' AND NOT improv.may_act_as(OLD.owner) THEN
    RAISE EXCEPTION 'only a superuser or a member of role % may change the owner of model %',
      OLD.owner, OLD.name USING ERRCODE = 'insufficient_privilege';
  END IF;
  IF NOT improv.may_act_as(NEW.owner) THEN
    RAISE EXCEPTION 'only a superuser or a member of role % may make it a model''s owner',
      NEW.owner USING ERRCODE = 'insufficient_privilege';
  END IF;
  RETURN NEW;
END $$;
CREATE TRIGGER check_owner BEFORE INSERT OR UPDATE OF owner ON improv.model
  FOR EACH ROW EXECUTE FUNCTION improv.check_owner();
-- Row-level security on the catalog: a model's rows are read by anyone who
-- may use schema improv (names and formulas: status reads them), and
-- changed only by those who may act as its owner. Its items (improv.item:
-- the bound tables' keys), input cells (improv.cell) and other state
-- (improv.meta: scenario overrides, SQL sources; improv.sync_state: a
-- last_error quotes them) are data, read only by them too. A superuser, the sync worker and a writer's trigger or commit
-- (which reads the catalog as the bootstrap superuser) bypass it.
ALTER TABLE improv.model ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.model FOR SELECT USING (true);
CREATE POLICY write ON improv.model USING (improv.may_act_as(owner));
ALTER TABLE improv.category ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.category FOR SELECT USING (true);
CREATE POLICY write ON improv.category USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.item ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.item FOR SELECT USING (improv.may_act_as((SELECT m.owner FROM improv.model m WHERE m.id OPERATOR(pg_catalog.=) model_id)));
CREATE POLICY write ON improv.item USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.measure ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.measure FOR SELECT USING (true);
CREATE POLICY write ON improv.measure USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.binding ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.binding FOR SELECT USING (true);
CREATE POLICY write ON improv.binding USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.cell ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.cell FOR SELECT USING (improv.may_act_as((SELECT m.owner FROM improv.model m WHERE m.id OPERATOR(pg_catalog.=) model_id)));
CREATE POLICY write ON improv.cell USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.view ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.view FOR SELECT USING (true);
CREATE POLICY write ON improv.view USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.meta ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.meta FOR SELECT USING (improv.may_act_as((SELECT m.owner FROM improv.model m WHERE m.id OPERATOR(pg_catalog.=) model_id)));
CREATE POLICY write ON improv.meta USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.model_version ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.model_version FOR SELECT USING (true);
CREATE POLICY write ON improv.model_version USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.category_binding ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.category_binding FOR SELECT USING (true);
CREATE POLICY write ON improv.category_binding USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.lambda ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.lambda FOR SELECT USING (true);
CREATE POLICY write ON improv.lambda USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
ALTER TABLE improv.sync_state ENABLE ROW LEVEL SECURITY;
CREATE POLICY read ON improv.sync_state FOR SELECT USING (improv.may_act_as((SELECT m.owner FROM improv.model m WHERE m.id OPERATOR(pg_catalog.=) model_id)));
CREATE POLICY write ON improv.sync_state USING (improv.may_act_as((SELECT m.owner FROM improv.model m
  WHERE m.id OPERATOR(pg_catalog.=) model_id)));
"#,
    name = "check_owner",
    requires = ["dump_catalog", "l2_logical"]
);

extension_sql!(
    r#"
-- The roles (see the README's Privileges). Roles are cluster-wide: made here
-- when missing (another database's install, or the DBA, may have made them),
-- and kept by DROP EXTENSION. improv_user builds models: schema USAGE, the
-- API (EXECUTE: PUBLIC has it too, unless the DBA revokes it), the catalog
-- DML that row-level security confines to the models it may act as the
-- owner of, and improv.models. No UPDATE on improv.sync_state (the
-- worker's progress) and nothing on improv.slot_to_drop (the worker drops
-- the slots it names). improv_admin enrolls builders (ADMIN OPTION on
-- improv_user) and acts on no one else's model: acting on a model is acting
-- as its owner, so acting on every model would be acting as every owner,
-- superusers included. Only a superuser does that. improv_reader is a
-- role a model's access policies restrict: schema USAGE, the functions
-- Cedar filters, and improv.model and improv.models (names and owners are
-- public to it). improv_user has all of that already; improv_admin enrolls
-- readers as it enrolls builders.
DO $$
BEGIN
  IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) 'improv_user') THEN
    CREATE ROLE improv_user NOLOGIN;
  END IF;
  IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) 'improv_admin') THEN
    CREATE ROLE improv_admin NOLOGIN;
    GRANT improv_user TO improv_admin WITH ADMIN OPTION;
  END IF;
  IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname OPERATOR(pg_catalog.=) 'improv_reader') THEN
    CREATE ROLE improv_reader NOLOGIN;
  END IF;
  IF NOT EXISTS (SELECT FROM pg_catalog.pg_auth_members a
                 WHERE a.roleid OPERATOR(pg_catalog.=) 'improv_reader'::pg_catalog.regrole
                   AND a.member OPERATOR(pg_catalog.=) 'improv_admin'::pg_catalog.regrole
                   AND a.admin_option) THEN
    GRANT improv_reader TO improv_admin WITH ADMIN OPTION;
  END IF;
END $$;
-- Every model, for anyone who may read improv.model (whose read policy is
-- true): may_change says whether the caller may act as its owner.
CREATE VIEW improv.models WITH (security_invoker = true) AS
SELECT m.name, m.owner, m.sync_mode, improv.may_act_as(m.owner) AS may_change,
       'improv_' OPERATOR(pg_catalog.||) pg_catalog.lower(m.name) AS result_schema
FROM improv.model m;
GRANT USAGE ON SCHEMA improv TO improv_user;
GRANT SELECT, INSERT, UPDATE, DELETE ON improv.model, improv.category, improv.item,
  improv.measure, improv.binding, improv.category_binding, improv.cell, improv.view,
  improv.meta, improv.model_version, improv.lambda TO improv_user;
GRANT SELECT, INSERT, DELETE ON improv.sync_state TO improv_user;
GRANT USAGE ON SEQUENCE improv.model_id_seq TO improv_user;
GRANT SELECT ON improv.models TO improv_user;
-- Row-level security shows each owner its own models' rows.
GRANT SELECT ON improv.policy, improv.policy_audit TO improv_user;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA improv TO improv_user;
GRANT USAGE ON SCHEMA improv TO improv_reader;
GRANT SELECT ON improv.model, improv.models TO improv_reader;
GRANT EXECUTE ON FUNCTION improv.categories(text), improv.items(text), improv.measures(text),
  improv.cells(text, text), improv.set_cells(text, jsonb), improv.define(text, text, boolean),
  improv.drop_measure(text, text), improv.explain_access(text, text, jsonb, text),
  improv.policies(text), improv.cell_rule(bigint, bigint),
  improv.cell_name(bigint, bigint, integer, integer), improv.row_visible(bigint, bigint, "any"), improv.cell_visible(bigint, bigint, text[]),
  improv.unrestricted(bigint), improv.may_act_as(regrole) TO improv_reader;
"#,
    name = "roles",
    finalize
);

/// Whether row-level security filters what `role` reads from `rel` (a
/// policy applies to it, it neither owns the table nor bypasses RLS).
pub(crate) fn rls_applies(rel: pg_sys::Oid, role: pg_sys::Oid) -> bool {
    // SAFETY: a catalog lookup; `noError` makes it return, not raise.
    let r = unsafe { pg_sys::check_enable_rls(rel, role, true) };
    r == pg_sys::CheckEnableRlsResult::RLS_ENABLED as i32
}
