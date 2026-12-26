pub const DDL: &str = r#"
CREATE TABLE IF NOT EXISTS projects (
    id             TEXT PRIMARY KEY,
    epoch          TEXT NOT NULL,
    config_toml    TEXT NOT NULL,
    config_version INTEGER NOT NULL DEFAULT 1,
    change_seq     INTEGER NOT NULL DEFAULT 0,
    prune_floor    INTEGER NOT NULL DEFAULT -1,
    high_water     INTEGER NOT NULL DEFAULT 0,
    created_at     TEXT NOT NULL,
    updated_at     TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    project_id            TEXT NOT NULL,
    uid                   TEXT NOT NULL,
    key_prefix            TEXT NOT NULL,
    key_num               INTEGER NOT NULL,
    title                 TEXT NOT NULL,
    state                 TEXT NOT NULL,
    created               TEXT NOT NULL,
    updated               TEXT NOT NULL,
    due                   TEXT,
    priority              INTEGER NOT NULL,
    body                  TEXT NOT NULL,
    renumbered_from       TEXT,
    possible_duplicate_of TEXT,
    seq                   INTEGER NOT NULL,
    PRIMARY KEY (project_id, uid),
    FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_tasks_project_seq ON tasks (project_id, seq);
CREATE INDEX IF NOT EXISTS idx_tasks_uid ON tasks (uid);

CREATE TABLE IF NOT EXISTS task_tags (
    project_id TEXT NOT NULL,
    uid        TEXT NOT NULL,
    ord        INTEGER NOT NULL,
    tag        TEXT NOT NULL,
    PRIMARY KEY (project_id, uid, ord),
    FOREIGN KEY (project_id, uid) REFERENCES tasks(project_id, uid) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS task_dependencies (
    project_id   TEXT NOT NULL,
    uid          TEXT NOT NULL,
    ord          INTEGER NOT NULL,
    prerequisite TEXT NOT NULL,
    PRIMARY KEY (project_id, uid, ord),
    FOREIGN KEY (project_id, uid) REFERENCES tasks(project_id, uid) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS task_fields (
    project_id TEXT NOT NULL,
    uid        TEXT NOT NULL,
    name       TEXT NOT NULL,
    kind       TEXT NOT NULL,
    value      TEXT NOT NULL,
    PRIMARY KEY (project_id, uid, name),
    FOREIGN KEY (project_id, uid) REFERENCES tasks(project_id, uid) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS task_priorities (
    project_id      TEXT NOT NULL,
    uid             TEXT NOT NULL,
    priority_name   TEXT NOT NULL,
    legacy_priority INTEGER NOT NULL,
    PRIMARY KEY (project_id, uid),
    FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS task_parents (
    project_id TEXT NOT NULL,
    uid        TEXT NOT NULL,
    parent_uid TEXT NOT NULL,
    PRIMARY KEY (project_id, uid),
    FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_task_parents_parent ON task_parents (parent_uid);

CREATE TABLE IF NOT EXISTS deleted (
    project_id TEXT NOT NULL,
    uid        TEXT NOT NULL,
    seq        INTEGER NOT NULL,
    deleted_at INTEGER NOT NULL,
    PRIMARY KEY (project_id, uid),
    FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_deleted_project_seq ON deleted (project_id, seq);
"#;
