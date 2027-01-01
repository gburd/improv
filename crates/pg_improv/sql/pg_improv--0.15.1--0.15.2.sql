-- pg_improv 0.15.1 -> 0.15.2 (ALTER EXTENSION pg_improv UPDATE).
-- The fixes are in the new .so.
-- First, the lock every sync worker transaction takes shared: the update
-- then holds no catalog lock while a poll reads (src/worker.rs, update_gate).
SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext('improv.update'));
-- CREATE EXTENSION grants improv_user every function; the updates that made
-- these three did not.
GRANT EXECUTE ON FUNCTION improv.item_changed(), improv.result_written(), improv.version_moved() TO improv_user;
