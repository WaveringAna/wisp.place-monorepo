/**
 * What the firehose service keeps about sites it may not fetch. Main-app's
 * migration runner creates these tables in one step, so a service that sees
 * `cas_purged` has all of them. None of it is ever shown to the public.
 */

/** Idempotent: safe to rerun, and each statement is additive. */
export const TAKEDOWN_SCHEMA_STATEMENTS: readonly string[] = [
	// One row each time a taken-down site's copies were thrown away. record_cid is NULL when
	// its first update had not finished.
	`CREATE TABLE IF NOT EXISTS takedown_purges (
		id BIGSERIAL PRIMARY KEY,
		did TEXT NOT NULL,
		rkey TEXT NOT NULL,
		record_cid TEXT,
		purged_at TIMESTAMPTZ NOT NULL DEFAULT now()
	)`,
	`CREATE INDEX IF NOT EXISTS idx_takedown_purges_site ON takedown_purges(did, rkey)`,
	// What those copies were, never what was in them. path is NULL for a body stored by an
	// update that had not finished; cas_key is NULL for a file stored before content addressing.
	`CREATE TABLE IF NOT EXISTS takedown_purged_files (
		purge_id BIGINT NOT NULL REFERENCES takedown_purges(id),
		path TEXT,
		cid TEXT,
		cas_key TEXT
	)`,
	`CREATE INDEX IF NOT EXISTS idx_takedown_purged_files_purge ON takedown_purged_files(purge_id)`,
	`CREATE INDEX IF NOT EXISTS idx_takedown_purged_files_key ON takedown_purged_files(cas_key)`,
	// Sites to read again once nothing forbids it.
	`CREATE TABLE IF NOT EXISTS takedown_missed (
		did TEXT NOT NULL,
		rkey TEXT NOT NULL,
		missed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
		PRIMARY KEY (did, rkey)
	)`,
	// Bodies an unfinished site update counts on. A purged body waits for these instead of for
	// the collector's grace period.
	`CREATE TABLE IF NOT EXISTS cas_claims (
		key TEXT NOT NULL,
		did TEXT NOT NULL,
		rkey TEXT NOT NULL,
		claimed_at BIGINT NOT NULL DEFAULT EXTRACT(EPOCH FROM NOW()),
		PRIMARY KEY (key, did, rkey)
	)`,
	`CREATE INDEX IF NOT EXISTS idx_cas_claims_site ON cas_claims(did, rkey)`,
	// Set once a taken-down site used the body: it goes as soon as nothing references it.
	`ALTER TABLE cas_objects ADD COLUMN IF NOT EXISTS purged_at BIGINT`,
	`CREATE INDEX IF NOT EXISTS idx_cas_objects_purged ON cas_objects(purged_at) WHERE refs = 0 AND purged_at IS NOT NULL`,
	// Purged bodies the bucket no longer has, in order. Each edge reads on from its own
	// position and drops its copies.
	`CREATE TABLE IF NOT EXISTS cas_purged (
		id BIGSERIAL PRIMARY KEY,
		key TEXT NOT NULL,
		deleted_at TIMESTAMPTZ NOT NULL DEFAULT now()
	)`,
]
