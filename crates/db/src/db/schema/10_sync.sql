-- ── Sync state ──────────────────────────────────────────────

-- Bifrost opaque cursor store (B2). Replaces the per-protocol cursor
-- tables.
-- bifrost owns the protocol-minted envelope bytes serialized by its
-- encode_envelope codec; ratatoskr owns the SQLite storage and lookup keys.
-- `checkpoint_blob` is the self-describing envelope (scope, protocol, BOTH
-- envelope versions, server_state bytes, advanced_through, partition,
-- progress_marker, BackfillProgress) and is the single source of truth for
-- the round-trip. The other columns are query keys minted from the typed
-- Checkpoint at write time, never authoritative: `scope_key` (serialized
-- CursorScope) for scope lookup, `kind` ('change' | 'backfill') to
-- discriminate, `partition_key` (Partition.0; empty blob for change cursors)
-- as the backfill PK dimension and `items_done` for diagnostics.
CREATE TABLE IF NOT EXISTS sync_cursors (
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    kind TEXT NOT NULL,                       -- 'change' | 'backfill'
    scope_key TEXT NOT NULL,                  -- serialized CursorScope
    partition_key BLOB NOT NULL DEFAULT X'',  -- Partition.0; empty for change
    items_done INTEGER NOT NULL DEFAULT 0,    -- BackfillProgress.items_done
    checkpoint_blob BLOB NOT NULL,            -- encode_envelope(&Checkpoint)
    row_tag BLOB,                             -- opaque change row identity
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    PRIMARY KEY (account_id, kind, scope_key, partition_key)
);

-- Authority is independent of checkpoint presence. Keep retirement history
-- across account resets, and store unsigned identities as fixed-width blobs.
CREATE TABLE IF NOT EXISTS sync_account_authority (
    account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    epoch BLOB NOT NULL,
    reset_generation BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS sync_lane_authority (
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    scope_key TEXT NOT NULL,
    kind TEXT NOT NULL,
    generation BLOB NOT NULL,
    retirement_op BLOB,
    PRIMARY KEY (account_id, scope_key, kind)
);
CREATE TABLE IF NOT EXISTS imap_membership_generations (
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    folder_id TEXT NOT NULL,
    identity_generation BLOB NOT NULL,
    PRIMARY KEY (account_id, folder_id)
);
CREATE TABLE IF NOT EXISTS sync_scope_lineages (
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    scope_key TEXT NOT NULL,
    lineage_id BLOB NOT NULL,
    identity_generation BLOB NOT NULL,
    PRIMARY KEY (account_id, scope_key)
);

-- Bifrost debt-ledger store. `apply_transition` hands the backend a
-- checkpoint and the account's whole DebtLedger as one atomic write; the
-- checkpoint half lands in sync_cursors above and the ledger half here, in
-- the same transaction. `ledger_blob` is bifrost's self-describing
-- encode_ledger envelope (versioned; decode_ledger owns migration), the
-- single source of truth - no query keys are minted from it because the
-- ledger is only ever read whole per account.
CREATE TABLE IF NOT EXISTS sync_ledgers (
    account_id TEXT NOT NULL PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
    ledger_blob BLOB NOT NULL,
    updated_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now'))
);

CREATE TABLE IF NOT EXISTS seen_ingest_markers (
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    scope_key TEXT NOT NULL,
    checkpoint_blob BLOB NOT NULL,
    created_at INTEGER NOT NULL DEFAULT (strftime('%s', 'now')),
    PRIMARY KEY (account_id, scope_key, checkpoint_blob)
);

CREATE TABLE IF NOT EXISTS shared_mailboxes (
    account_id TEXT NOT NULL,
    mailbox_id TEXT NOT NULL,
    display_name TEXT,
    is_sync_enabled INTEGER NOT NULL DEFAULT 0,
    email_address TEXT,
    is_visible INTEGER NOT NULL DEFAULT 1,
    discovered_at INTEGER NOT NULL DEFAULT (unixepoch()),
    revoked_at INTEGER,
    PRIMARY KEY (account_id, mailbox_id),
    FOREIGN KEY (account_id) REFERENCES accounts(id) ON DELETE CASCADE
);

-- ── Offline queue ───────────────────────────────────────────

CREATE TABLE IF NOT EXISTS pending_operations (
    id TEXT PRIMARY KEY,
    account_id TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
    operation_type TEXT NOT NULL,
    resource_id TEXT NOT NULL,
    params TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    retry_count INTEGER DEFAULT 0,
    max_retries INTEGER DEFAULT 10,
    next_retry_at INTEGER,
    created_at INTEGER DEFAULT (unixepoch()),
    error_message TEXT
);
CREATE INDEX IF NOT EXISTS idx_pending_ops_status ON pending_operations(status, next_retry_at);
CREATE INDEX IF NOT EXISTS idx_pending_ops_resource ON pending_operations(account_id, resource_id);

-- ── Cross-store invariant pass cursors (Phase 8-2) ──────────
-- One row per content store. Updated to unixepoch() during the
-- graceful shutdown drain, just before the clean_shutdown sentinel
-- write. The startup invariant pass scans only rows whose store-side
-- timestamp (bodies.inserted_at, inline_images.created_at,
-- attachment_extracted_text.extracted_at) exceeds the cursor, bounding
-- the scan on a 200 GB mailbox after a non-graceful exit.
--
-- Defense-in-depth, not load-bearing: the per-account initial-sync reset
-- + next initial-style sync handles correctness regardless of what the
-- cursor-bounded scan misses.
CREATE TABLE IF NOT EXISTS clean_shutdown_cursors (
    store_name TEXT PRIMARY KEY,
    last_clean_shutdown_at INTEGER NOT NULL DEFAULT 0
);
