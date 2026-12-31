-- pg_improv 0.15.0 -> 0.15.1 (ALTER EXTENSION pg_improv UPDATE).
-- Most of 0.15.1's fixes are in the new .so.
-- First, the lock every sync worker transaction takes shared: the update
-- then holds no catalog lock while a poll reads (src/worker.rs, update_gate).
SELECT pg_catalog.pg_advisory_xact_lock(pg_catalog.hashtext('improv.update'));
-- A model's last_error can quote its tables, so improv.sync_state is read
-- only by those who may act as the owner. improv.status shows everyone else
-- the rest of it.
ALTER POLICY read ON improv.sync_state USING (improv.may_act_as((SELECT m.owner FROM improv.model m WHERE m.id OPERATOR(pg_catalog.=) model_id)));
