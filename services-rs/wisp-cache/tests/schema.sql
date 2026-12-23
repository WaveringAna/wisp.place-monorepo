-- The columns wisp-cache reads. The lock keeps tests starting together from creating them twice.
BEGIN;
SELECT pg_advisory_xact_lock(7);
CREATE TABLE IF NOT EXISTS site_cache (
    did TEXT NOT NULL,
    rkey TEXT NOT NULL,
    record_cid TEXT NOT NULL,
    file_cids JSONB NOT NULL DEFAULT '{}',
    file_objects JSONB,
    absent_since BIGINT,
    PRIMARY KEY (did, rkey)
);
CREATE TABLE IF NOT EXISTS site_settings_cache (
    did TEXT NOT NULL,
    rkey TEXT NOT NULL,
    record_cid TEXT NOT NULL,
    directory_listing BOOLEAN NOT NULL DEFAULT false,
    spa_mode TEXT,
    custom_404 TEXT,
    index_files JSONB,
    clean_urls BOOLEAN NOT NULL DEFAULT true,
    headers JSONB,
    PRIMARY KEY (did, rkey)
);
COMMIT;
