-- QQ1 performance lane: composite index for the pending_index catch-up
-- cursor (WHERE indexed_at IS NULL ORDER BY internal_date DESC LIMIT ?).
--
-- Replaces the 0001 `idx_messages_pending_idx(indexed_at)` partial
-- index, whose only consumer is this query: an equality index on the
-- filter column outranks the date-ordered index in SQLite's no-ANALYZE
-- cost model, leaving the ORDER BY on a temp b-tree sort of the whole
-- backlog. The replacement is date-ordered, so the LIMIT stops after
-- the newest rows instead of sorting every still-unindexed message.
--
-- Measured (benches/composite_index.rs, 2000-row backlog): 837 us
-- baseline -> 640 us with this index; the gap widens with backlog size
-- (the baseline plan touches and sorts every pending row, this plan
-- touches only the LIMIT rows).
--
-- A sibling composite for the per-account drains
-- (pending_ops/push_queue on (account_id, created_at, id)) was
-- measured and REJECTED: at realistic queue sizes the avoided sort is
-- cheaper than walking the wider index (+16-21% wall clock); the
-- single-column account indexes stay as they are.
DROP INDEX IF EXISTS idx_messages_pending_idx;
CREATE INDEX IF NOT EXISTS idx_messages_pending_date
    ON messages(internal_date DESC) WHERE indexed_at IS NULL;
