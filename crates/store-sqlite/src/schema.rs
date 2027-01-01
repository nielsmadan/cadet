pub const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS entries (
    project   TEXT NOT NULL,
    uid       TEXT NOT NULL,
    path      TEXT NOT NULL,
    revision  TEXT NOT NULL,
    first_seen_ms INTEGER NOT NULL,
    PRIMARY KEY (project, uid)
);
CREATE TABLE IF NOT EXISTS pending (
    project   TEXT NOT NULL,
    path      TEXT NOT NULL,
    revision  TEXT NOT NULL,
    since_ms  INTEGER NOT NULL,
    PRIMARY KEY (project, path)
);
CREATE TABLE IF NOT EXISTS pending_deletions (
    project   TEXT NOT NULL,
    uid       TEXT NOT NULL,
    since_ms  INTEGER NOT NULL,
    PRIMARY KEY (project, uid)
);
CREATE TABLE IF NOT EXISTS high_water (
    project   TEXT PRIMARY KEY,
    value     INTEGER NOT NULL
);
-- Cached display data. Spec §3: reads are served from the index, never from
-- the backend. Disposable like every other table here.
CREATE TABLE IF NOT EXISTS tasks (
    project   TEXT NOT NULL,
    uid       TEXT NOT NULL,
    key_num   INTEGER NOT NULL,
    key_prefix TEXT NOT NULL,
    title     TEXT NOT NULL,
    state     TEXT NOT NULL,
    due       TEXT,
    priority  INTEGER NOT NULL,
    body      TEXT NOT NULL DEFAULT '',
    created   TEXT NOT NULL DEFAULT '',
    updated   TEXT,
    renumbered_from TEXT,
    possible_duplicate_of TEXT,
    PRIMARY KEY (project, uid)
);
CREATE TABLE IF NOT EXISTS project_configs (
    project     TEXT PRIMARY KEY,
    config_toml TEXT NOT NULL
);
-- Paths whose key is due to be renumbered but has not been written back yet.
-- Renumbering is one of the three situations in which reconcile writes to a
-- user file (spec §5), so it waits out the same grace period as adoption:
-- no file is written until it has been observed unchanged across two scans
-- at least 60s apart.
CREATE TABLE IF NOT EXISTS pending_renumbers (
    project   TEXT NOT NULL,
    path      TEXT NOT NULL,
    revision  TEXT NOT NULL,
    since_ms  INTEGER NOT NULL,
    PRIMARY KEY (project, path)
);
-- The key number the list already shows for a task in `pending_renumbers`. It is
-- given to nobody else, and `high_water` rises to it only when the file is written.
CREATE TABLE IF NOT EXISTS shown_keys (
    project   TEXT NOT NULL,
    uid       TEXT NOT NULL,
    key_num   INTEGER NOT NULL,
    PRIMARY KEY (project, uid)
);
-- Tags and custom fields for the display cache. Separate tables rather than
-- delimited columns: a tag or a list item may contain any character, and a
-- delimiter that appears in the data is a silent corruption. Disposable like
-- `tasks` — rewritten wholesale by `cache_tasks`.
CREATE TABLE IF NOT EXISTS task_tags (
    project   TEXT NOT NULL,
    uid       TEXT NOT NULL,
    ord       INTEGER NOT NULL,
    tag       TEXT NOT NULL,
    PRIMARY KEY (project, uid, ord)
);
CREATE TABLE IF NOT EXISTS task_dependencies (
    project TEXT NOT NULL,
    uid TEXT NOT NULL,
    ord INTEGER NOT NULL,
    prerequisite TEXT NOT NULL,
    PRIMARY KEY (project, uid, ord)
);
CREATE TABLE IF NOT EXISTS task_fields (
    project   TEXT NOT NULL,
    uid       TEXT NOT NULL,
    name      TEXT NOT NULL,
    kind      TEXT NOT NULL,
    value     TEXT NOT NULL,
    PRIMARY KEY (project, uid, name)
);
CREATE TABLE IF NOT EXISTS task_priorities (
    project         TEXT NOT NULL,
    uid             TEXT NOT NULL,
    priority_name   TEXT NOT NULL,
    legacy_priority INTEGER NOT NULL,
    PRIMARY KEY (project, uid)
);
CREATE TABLE IF NOT EXISTS task_parents (
    project    TEXT NOT NULL,
    uid        TEXT NOT NULL,
    parent_uid TEXT NOT NULL,
    PRIMARY KEY (project, uid)
);
CREATE INDEX IF NOT EXISTS idx_task_parents_parent ON task_parents (parent_uid);
-- The delta cursor for a backend that serves them. Disposable with the rest
-- of the index: losing it forces a full snapshot, which is exactly the
-- recovery path, not a failure.
CREATE TABLE IF NOT EXISTS cursors (
    project TEXT PRIMARY KEY,
    cursor  BLOB NOT NULL
);
CREATE TABLE IF NOT EXISTS cached_hierarchy (
    project TEXT PRIMARY KEY,
    supported INTEGER NOT NULL,
    incomplete INTEGER NOT NULL,
    unshared INTEGER NOT NULL,
    hidden TEXT NOT NULL,
    peers TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS invalidate_hierarchy_on_cursor_insert AFTER INSERT ON cursors
BEGIN DELETE FROM cached_hierarchy WHERE project = NEW.project; END;
CREATE TRIGGER IF NOT EXISTS invalidate_hierarchy_on_cursor_update AFTER UPDATE ON cursors
BEGIN DELETE FROM cached_hierarchy WHERE project = NEW.project; END;
CREATE TRIGGER IF NOT EXISTS invalidate_hierarchy_on_cursor_delete AFTER DELETE ON cursors
BEGIN DELETE FROM cached_hierarchy WHERE project = OLD.project; END;
-- The store each project's rows were built from.
CREATE TABLE IF NOT EXISTS sources (
    project  TEXT PRIMARY KEY,
    location TEXT NOT NULL,
    store_id TEXT
);
CREATE TABLE IF NOT EXISTS snapshots (
    project       TEXT PRIMARY KEY,
    snapshot_hash TEXT NOT NULL,
    change_seq    INTEGER NOT NULL
);
-- What each configured source served when it last answered. A project it has
-- stopped listing keeps its row with `listed` 0.
CREATE TABLE IF NOT EXISTS source_listings (
    source         TEXT PRIMARY KEY,
    url            TEXT NOT NULL,
    synced_ms      INTEGER NOT NULL,
    server_version TEXT,
    provider       TEXT NOT NULL DEFAULT 'cadet',
    account_id     TEXT,
    completeness   TEXT NOT NULL DEFAULT 'complete',
    partial_reason TEXT,
    checkpoint     BLOB,
    capabilities   TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS source_projects (
    source       TEXT NOT NULL,
    project      TEXT NOT NULL,
    listed       INTEGER NOT NULL,
    storage      TEXT,
    status       TEXT NOT NULL DEFAULT 'listed',
    provider_id  TEXT,
    display_name TEXT,
    capabilities TEXT NOT NULL DEFAULT '',
    PRIMARY KEY (source, project)
);
CREATE TABLE IF NOT EXISTS remote_project_meta (
    project TEXT PRIMARY KEY,
    storage TEXT
);
CREATE TABLE IF NOT EXISTS source_task_keys (
    source_binding TEXT NOT NULL,
    project        TEXT NOT NULL,
    provider_id    TEXT NOT NULL,
    uid            TEXT NOT NULL,
    key_num        INTEGER NOT NULL,
    PRIMARY KEY (source_binding, project, provider_id),
    UNIQUE (source_binding, project, key_num)
);
-- When a remote project's rows last matched its server.
CREATE TABLE IF NOT EXISTS syncs (
    project   TEXT PRIMARY KEY,
    synced_ms INTEGER NOT NULL
);
-- `checkpoint` is written only together with the records and task rows it stands for.
CREATE TABLE IF NOT EXISTS source_streams (
    source     TEXT PRIMARY KEY,
    binding    TEXT NOT NULL,
    generation TEXT NOT NULL,
    checkpoint BLOB,
    synced_ms  INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS source_stream_records (
    source      TEXT NOT NULL,
    kind        TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    project     TEXT,
    payload     TEXT NOT NULL,
    PRIMARY KEY (source, kind, provider_id)
);
-- Until when a provider asked not to be contacted again for an account.
CREATE TABLE IF NOT EXISTS source_waits (
    binding  TEXT PRIMARY KEY,
    until_ms INTEGER NOT NULL
);
-- Key numbers handed to a client that has not created its task yet.
CREATE TABLE IF NOT EXISTS key_reservations (
    project TEXT NOT NULL,
    key_num INTEGER NOT NULL,
    PRIMARY KEY (project, key_num)
);
"#;

/// Created separately from `DDL` because it can legitimately fail on an index
/// built before the constraint existed — see `SqliteIndex::open`. Keys are
/// never reused (spec §5), so two live tasks sharing one key is always a bug;
/// this makes it a loud error at the point of insertion instead of a silent
/// duplicate that leaves one of the two tasks permanently unreachable by
/// `show`/`done`/`mv`/`rm`.
/// The name is deliberately NOT the old non-unique `tasks_by_key`: `IF NOT
/// EXISTS` matches on name alone, so reusing it would silently leave an index
/// built before this constraint without one.
pub const UNIQUE_KEY_INDEX: &str = "DROP INDEX IF EXISTS tasks_by_key;
CREATE UNIQUE INDEX IF NOT EXISTS tasks_unique_key ON tasks (project, key_prefix, key_num);";
