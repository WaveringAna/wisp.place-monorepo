-- The private_* tables of apps/main-app/src/lib/migrations.ts.
CREATE TABLE private_sites (
    site_id TEXT PRIMARY KEY,
    owner_did TEXT NOT NULL,
    name TEXT NOT NULL,
    file_count INTEGER NOT NULL DEFAULT 0 CONSTRAINT private_sites_file_count_nonnegative_check CHECK (file_count >= 0) CONSTRAINT private_sites_file_count_limit_check CHECK (file_count <= 500),
    total_bytes BIGINT NOT NULL DEFAULT 0 CONSTRAINT private_sites_total_bytes_nonnegative_check CHECK (total_bytes >= 0) CONSTRAINT private_sites_total_bytes_limit_check CHECK (total_bytes <= 104857600),
    state TEXT NOT NULL DEFAULT 'ready' CONSTRAINT private_sites_state_check CHECK (state IN ('staging', 'ready', 'deleting')),
    staging_lease_token_hash TEXT,
    staging_lease_expires_at TIMESTAMPTZ,
    expires_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CONSTRAINT private_sites_staging_lease_check CHECK (
        (state = 'staging' AND staging_lease_token_hash IS NOT NULL AND staging_lease_expires_at IS NOT NULL)
        OR (state <> 'staging' AND staging_lease_token_hash IS NULL AND staging_lease_expires_at IS NULL)
    )
);
CREATE TABLE private_site_files (
    site_id TEXT NOT NULL REFERENCES private_sites(site_id) ON DELETE CASCADE,
    path TEXT NOT NULL,
    size BIGINT NOT NULL CONSTRAINT private_site_files_size_nonnegative_check CHECK (size >= 0) CONSTRAINT private_site_files_size_limit_check CHECK (size <= 104857600),
    mime_type TEXT,
    sha256 TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (site_id, path)
);
CREATE TABLE private_site_shares (
    share_id TEXT PRIMARY KEY,
    site_id TEXT NOT NULL REFERENCES private_sites(site_id) ON DELETE CASCADE,
    token_hash TEXT NOT NULL,
    token_prefix TEXT NOT NULL,
    label TEXT,
    expires_at TIMESTAMPTZ,
    revoked_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ,
    audience_did TEXT
);
CREATE TABLE private_site_sessions (
    session_id TEXT PRIMARY KEY,
    secret_hash TEXT NOT NULL,
    site_id TEXT NOT NULL REFERENCES private_sites(site_id) ON DELETE CASCADE,
    kind TEXT NOT NULL,
    owner_did TEXT,
    share_id TEXT REFERENCES private_site_shares(share_id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE TABLE private_site_handoffs (
    handoff_id TEXT PRIMARY KEY,
    secret_hash TEXT NOT NULL,
    site_id TEXT NOT NULL REFERENCES private_sites(site_id) ON DELETE CASCADE,
    owner_did TEXT,
    share_id TEXT REFERENCES private_site_shares(share_id) ON DELETE CASCADE,
    expires_at TIMESTAMPTZ NOT NULL,
    consumed_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
