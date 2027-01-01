-- pg_improv 0.15.1 -> 0.15.2 (ALTER EXTENSION pg_improv UPDATE).
-- pg_restore with several jobs keeps every model; the rest is in the new .so.
-- First, the lock every sync worker transaction takes shared: the update
-- then holds no catalog lock while a poll reads (src/worker.rs, update_gate).
SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext('improv.update'));
-- CREATE EXTENSION grants improv_user every function; the updates that made
-- these three did not.
GRANT EXECUTE ON FUNCTION improv.item_changed(), improv.result_written(), improv.version_moved() TO improv_user;
-- pg_restore -j loads the catalog's tables in any order, and CREATE EXTENSION
-- made their foreign keys before any row: a model's rows may come before the
-- model.  So while a dump's script inserts into a table with such a key, that
-- statement runs as a replica's, which checks no foreign key; the dump's own
-- rows satisfy them once all are in.  restore_begin's WHEN knows a script by
-- the two settings pg_dump starts each with.  Only a role that may set
-- session_replication_role gets this (the function runs as its caller); for
-- any other role, and in every other session, the keys hold.
-- The advisory lock lasts as long as the session, so that whoever sees a model
-- from a dump sees the lock: until it goes, the sync worker leaves the models
-- alone (src/worker.rs, RESTORING), and the restore's own rows recompute
-- nothing (src/commit.rs, restoring).  improv.model has no such key and takes
-- only the lock.
CREATE FUNCTION improv.restore_rows() RETURNS trigger LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp AS $$
BEGIN
  IF TG_LEVEL OPERATOR(pg_catalog.=) 'ROW' THEN
    NEW.confirmed_lsn := NULL;
    NEW.last_applied_at := NULL;
    RETURN NEW;
  END IF;
  IF TG_WHEN OPERATOR(pg_catalog.=) 'AFTER' THEN
    PERFORM pg_catalog.set_config('session_replication_role', pg_catalog.current_setting('improv.replication_role'), true),
            pg_catalog.set_config('improv.replication_role', '', true);
    RETURN NULL;
  END IF;
  PERFORM pg_catalog.pg_advisory_lock_shared(pg_catalog.hashtext('improv.restore'));
  IF TG_TABLE_NAME OPERATOR(pg_catalog.<>) 'model' AND pg_catalog.has_parameter_privilege('session_replication_role', 'SET') THEN
    PERFORM pg_catalog.set_config('improv.replication_role', pg_catalog.current_setting('session_replication_role'), true),
            pg_catalog.set_config('session_replication_role', 'replica', true);
  END IF;
  RETURN NULL;
END $$;
DO $$
DECLARE t text;
BEGIN
  -- Every dumped table with a key.
  FOREACH t IN ARRAY ARRAY['category', 'item', 'measure', 'binding', 'category_binding', 'cell', 'view',
                           'meta', 'model_version', 'lambda', 'sync_state', 'policy'] LOOP
    EXECUTE pg_catalog.format($t$
      CREATE TRIGGER restore_begin BEFORE INSERT ON improv.%1$I FOR EACH STATEMENT
        WHEN (pg_catalog.current_setting('check_function_bodies') OPERATOR(pg_catalog.=) 'off'
          AND pg_catalog.current_setting('search_path') OPERATOR(pg_catalog.=) '')
        EXECUTE FUNCTION improv.restore_rows();
      CREATE TRIGGER restore_end AFTER INSERT ON improv.%1$I FOR EACH STATEMENT
        WHEN (pg_catalog.current_setting('improv.replication_role', true) OPERATOR(pg_catalog.<>) '')
        EXECUTE FUNCTION improv.restore_rows();
      ALTER TABLE improv.%1$I ENABLE REPLICA TRIGGER restore_end $t$, t);
  END LOOP;
END $$;
CREATE TRIGGER restore_begin BEFORE INSERT ON improv.model FOR EACH STATEMENT
  WHEN (pg_catalog.current_setting('check_function_bodies') OPERATOR(pg_catalog.=) 'off'
    AND pg_catalog.current_setting('search_path') OPERATOR(pg_catalog.=) '')
  EXECUTE FUNCTION improv.restore_rows();
-- A dumped position is in the WAL of the server it was dumped on.  One ahead of
-- this server's would have the worker skip every change until it gets there:
-- without one, it rebuilds the model first.
CREATE TRIGGER restore_position BEFORE INSERT ON improv.sync_state FOR EACH ROW
  WHEN (pg_catalog.current_setting('improv.replication_role', true) OPERATOR(pg_catalog.<>) '')
  EXECUTE FUNCTION improv.restore_rows();
ALTER TABLE improv.sync_state ENABLE REPLICA TRIGGER restore_position;
CREATE FUNCTION improv.model_made() RETURNS trigger
  LANGUAGE c AS 'MODULE_PATHNAME', 'model_made_wrapper';
CREATE TRIGGER model_made AFTER INSERT ON improv.model FOR EACH ROW
  WHEN (pg_catalog.current_setting('check_function_bodies') OPERATOR(pg_catalog.<>) 'off'
    OR pg_catalog.current_setting('search_path') OPERATOR(pg_catalog.<>) '')
  EXECUTE FUNCTION improv.model_made();
-- Restored bindings too must reach every backend's cache (src/commit.rs).
ALTER TABLE improv.binding ENABLE ALWAYS TRIGGER commit_sync;
-- As CREATE EXTENSION grants every function.
GRANT EXECUTE ON FUNCTION improv.restore_rows(), improv.model_made() TO improv_user;
