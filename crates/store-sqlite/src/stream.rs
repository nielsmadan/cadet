use crate::{
    CachedHierarchy, DiscoveryRecord, IndexError, Source, SqliteIndex, begin_immediate,
    priorities_from_toml,
};
use cadet_core::{Cursor, IndexEntry, Task, TaskUid, revision};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamRecord {
    pub kind: String,
    pub provider_id: String,
    pub project: Option<String>,
    pub payload: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceStream {
    pub binding: String,
    pub generation: String,
    // Missing once a project was forgotten: the next request has to ask for everything.
    pub checkpoint: Option<Vec<u8>>,
    pub synced_ms: i64,
    pub records: Vec<StreamRecord>,
}

pub struct ProjectProjection {
    pub project: String,
    pub location: String,
    pub store_id: Option<String>,
    pub config_toml: String,
    pub tasks: Vec<Task>,
    pub cursor: Cursor,
    // False for a project the provider no longer serves, whose rows are only kept consistent.
    pub is_served: bool,
}

pub struct StreamCommit<'a> {
    pub binding: &'a str,
    // The generation on record when the request started, whatever binding it had.
    pub seen: Option<&'a str>,
    pub checkpoint: &'a [u8],
    pub upserts: &'a [StreamRecord],
    pub deletes: &'a [(String, String)],
    pub listing: DiscoveryRecord<'a>,
    pub projections: &'a [ProjectProjection],
    // Projects the answer confirms without changing them.
    pub confirmed: &'a [String],
    // Asked while the index is locked: whether the source is still configured as the request assumed.
    pub is_wanted: &'a dyn Fn() -> bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamCommitOutcome {
    Committed,
    // Another writer moved the stream on after `seen`; nothing was written.
    Superseded,
    // The source was changed or removed; nothing was written.
    Unwanted,
}

impl SqliteIndex {
    pub fn source_stream(&self, source: &str) -> Result<Option<SourceStream>, IndexError> {
        self.read_together(|| {
            let Some(mut stream) = self
                .conn
                .query_row(
                    "SELECT binding, generation, checkpoint, synced_ms
                       FROM source_streams WHERE source = ?1",
                    params![source],
                    |r| {
                        Ok(SourceStream {
                            binding: r.get(0)?,
                            generation: r.get(1)?,
                            checkpoint: r.get(2)?,
                            synced_ms: r.get(3)?,
                            records: Vec::new(),
                        })
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };
            let mut statement = self.conn.prepare(
                "SELECT kind, provider_id, project, payload FROM source_stream_records
                  WHERE source = ?1 ORDER BY kind, provider_id",
            )?;
            stream.records = statement
                .query_map(params![source], |r| {
                    Ok(StreamRecord {
                        kind: r.get(0)?,
                        provider_id: r.get(1)?,
                        project: r.get(2)?,
                        payload: r.get(3)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            Ok(Some(stream))
        })
    }

    // Records, every affected project's rows and the checkpoint become visible together or not at all.
    pub fn commit_source_stream(
        &self,
        commit: StreamCommit<'_>,
    ) -> Result<StreamCommitOutcome, IndexError> {
        let source = commit.listing.source;
        let now_ms = commit.listing.now_ms;
        let tx = begin_immediate(&self.conn)?;
        let current: Option<(String, String)> = tx
            .query_row(
                "SELECT generation, binding FROM source_streams WHERE source = ?1",
                params![source],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if current.as_ref().map(|(generation, _)| generation.as_str()) != commit.seen {
            return Ok(StreamCommitOutcome::Superseded);
        }
        if !(commit.is_wanted)() {
            return Ok(StreamCommitOutcome::Unwanted);
        }
        if current.is_some_and(|(_, binding)| binding != commit.binding) {
            Self::forget_stream_in(&tx, source)?;
        }
        Self::record_discovery_in(&tx, commit.listing)?;

        let prefix = format!("{source}/");
        let mut homes = Self::task_homes_in(&tx, &prefix)?;
        for projection in commit.projections {
            for task in &projection.tasks {
                for project in homes.remove(&task.uid).unwrap_or_default() {
                    if project != projection.project {
                        Self::forget_in(&tx, &project, &task.uid)?;
                        tx.execute("DELETE FROM cursors WHERE project = ?1", params![project])?;
                    }
                }
            }
        }
        for projection in commit.projections {
            Self::write_projection_in(&tx, projection, now_ms)?;
        }
        for project in commit.confirmed {
            Self::record_sync_in(&tx, project, now_ms)?;
        }

        for (kind, provider_id) in commit.deletes {
            tx.execute(
                "DELETE FROM source_stream_records
                  WHERE source = ?1 AND kind = ?2 AND provider_id = ?3",
                params![source, kind, provider_id],
            )?;
        }
        for record in commit.upserts {
            tx.execute(
                "INSERT OR REPLACE INTO source_stream_records
                 (source, kind, provider_id, project, payload) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    source,
                    record.kind,
                    record.provider_id,
                    record.project,
                    record.payload
                ],
            )?;
        }
        tx.execute(
            "INSERT OR REPLACE INTO source_streams
             (source, binding, generation, checkpoint, synced_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                source,
                commit.binding,
                TaskUid::generate().as_str(),
                commit.checkpoint,
                now_ms
            ],
        )?;
        tx.commit()?;
        Ok(StreamCommitOutcome::Committed)
    }

    pub fn source_wait(&self, binding: &str) -> Result<Option<i64>, IndexError> {
        Ok(self
            .conn
            .query_row(
                "SELECT until_ms FROM source_waits WHERE binding = ?1",
                params![binding],
                |r| r.get(0),
            )
            .optional()?)
    }

    // Never shortens a wait another process was given, unless a wrong clock put it past `latest_ms`.
    pub fn extend_source_wait(
        &self,
        binding: &str,
        until_ms: i64,
        latest_ms: i64,
    ) -> Result<(), IndexError> {
        self.conn.execute(
            "INSERT INTO source_waits (binding, until_ms) VALUES (?1, ?2)
             ON CONFLICT(binding) DO UPDATE SET until_ms =
               CASE WHEN until_ms > ?3 THEN excluded.until_ms
                    ELSE max(until_ms, excluded.until_ms) END",
            params![binding, until_ms, latest_ms],
        )?;
        Ok(())
    }

    fn task_homes_in(
        conn: &Connection,
        prefix: &str,
    ) -> Result<BTreeMap<TaskUid, BTreeSet<String>>, IndexError> {
        let mut statement = conn.prepare(
            "SELECT uid, project FROM entries WHERE substr(project, 1, length(?1)) = ?1
             UNION SELECT uid, project FROM tasks WHERE substr(project, 1, length(?1)) = ?1",
        )?;
        let rows = statement.query_map(params![prefix], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut homes: BTreeMap<TaskUid, BTreeSet<String>> = BTreeMap::new();
        for row in rows {
            let (uid, project) = row?;
            if let Some(uid) = TaskUid::parse(&uid) {
                homes.entry(uid).or_default().insert(project);
            }
        }
        Ok(homes)
    }

    fn write_projection_in(
        conn: &Connection,
        projection: &ProjectProjection,
        now_ms: i64,
    ) -> Result<(), IndexError> {
        let project = projection.project.as_str();
        let current = Source {
            location: projection.location.clone(),
            store_id: projection.store_id.clone(),
        };
        Self::bind_source_in(conn, project, &current)?;
        for table in [
            "entries",
            "pending",
            "pending_deletions",
            "pending_renumbers",
            "shown_keys",
        ] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE project = ?1"),
                params![project],
            )?;
        }
        for task in &projection.tasks {
            let entry = IndexEntry {
                uid: task.uid.clone(),
                path: task.uid.as_str().to_string(),
                revision: revision(task),
                first_seen_ms: now_ms,
            };
            Self::upsert_entry_row(conn, project, &entry)?;
        }
        if let Some(highest) = projection.tasks.iter().map(|task| task.key.number).max() {
            Self::bump_high_water_in(conn, project, highest)?;
        }
        let priorities = priorities_from_toml(&projection.config_toml);
        Self::replace_tasks_in(conn, project, &projection.tasks, None, &priorities)?;
        Self::upsert_project_config_in(conn, project, &projection.config_toml)?;
        Self::set_cursor_in(conn, project, &projection.cursor)?;
        let hierarchy = CachedHierarchy {
            supported: true,
            ..Default::default()
        };
        Self::store_hierarchy(conn, project, hierarchy)?;
        if projection.is_served {
            Self::record_sync_in(conn, project, now_ms)?;
        }
        Ok(())
    }

    pub(crate) fn forget_stream_in(conn: &Connection, source: &str) -> Result<(), IndexError> {
        for table in ["source_streams", "source_stream_records"] {
            conn.execute(
                &format!("DELETE FROM {table} WHERE source = ?1"),
                params![source],
            )?;
        }
        Ok(())
    }

    // Changes since the checkpoint would not bring the project's unchanged tasks back.
    pub(crate) fn forget_stream_project_in(
        conn: &Connection,
        source: &str,
        project: &str,
    ) -> Result<(), IndexError> {
        conn.execute(
            "DELETE FROM source_stream_records WHERE source = ?1 AND project = ?2",
            params![source, project],
        )?;
        conn.execute(
            "UPDATE source_streams SET generation = ?2, checkpoint = NULL WHERE source = ?1",
            params![source, TaskUid::generate().as_str()],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiscoveredProjectRecord, SavedListingCompleteness, SavedProjectStatus};
    use cadet_core::{SourceCapabilities, TaskKey};

    const CONFIG: &str = "[project]\nid = \"a\"\nname = \"Home\"\nprefix = \"HOME\"\n\
        [workflow]\nstates = [\"open\", \"done\"]\ninitial = \"open\"\nterminal = [\"done\"]\n";
    const ALPHA: &str = "binding-alpha";
    const BETA: &str = "binding-beta";

    struct Step<'a> {
        binding: &'a str,
        seen: Option<&'a str>,
        checkpoint: &'a str,
        projects: &'a [(&'a str, &'a [&'a str])],
    }

    fn uid(id: &str) -> TaskUid {
        TaskUid::derived(&["stream-test", id])
    }

    fn task(id: &str, number: u32) -> Task {
        let at: jiff::Timestamp = "2026-03-28T07:00:00Z".parse().unwrap();
        Task {
            uid: uid(id),
            key: TaskKey::new("HOME", number),
            title: id.to_string(),
            state: "open".into(),
            created: at,
            updated: at,
            due: None,
            priority: Default::default(),
            tags: Vec::new(),
            renumbered_from: None,
            possible_duplicate_of: None,
            depends_on: Vec::new(),
            parent: None,
            fields: Default::default(),
            body: String::new(),
        }
    }

    fn listed(id: &str) -> DiscoveredProjectRecord {
        DiscoveredProjectRecord {
            id: id.to_string(),
            storage: None,
            status: SavedProjectStatus::Listed,
            provider_id: Some(id.to_string()),
            display_name: Some(id.to_string()),
            capabilities: SourceCapabilities::read_only(),
        }
    }

    fn try_commit(index: &SqliteIndex, step: Step<'_>) -> Result<StreamCommitOutcome, IndexError> {
        commit_if(index, step, &|| true)
    }

    fn commit_if(
        index: &SqliteIndex,
        step: Step<'_>,
        is_wanted: &dyn Fn() -> bool,
    ) -> Result<StreamCommitOutcome, IndexError> {
        let projections: Vec<_> = step
            .projects
            .iter()
            .map(|(project, ids)| ProjectProjection {
                project: format!("todo/{project}"),
                location: format!("{}:{project}", step.binding),
                store_id: Some(step.binding.to_string()),
                config_toml: CONFIG.to_string(),
                tasks: ids.iter().zip(1..).map(|(id, n)| task(id, n)).collect(),
                cursor: Cursor(step.checkpoint.as_bytes().to_vec()),
                is_served: true,
            })
            .collect();
        let records: Vec<_> = step
            .projects
            .iter()
            .flat_map(|(project, ids)| {
                ids.iter().map(|id| StreamRecord {
                    kind: "task".into(),
                    provider_id: id.to_string(),
                    project: Some(project.to_string()),
                    payload: "{}".into(),
                })
            })
            .collect();
        let projects: Vec<_> = step.projects.iter().map(|(id, _)| listed(id)).collect();
        index.commit_source_stream(StreamCommit {
            binding: step.binding,
            seen: step.seen,
            checkpoint: step.checkpoint.as_bytes(),
            upserts: &records,
            deletes: &[],
            listing: DiscoveryRecord {
                source: "todo",
                provider: "example",
                url: "https://example.com",
                account_id: Some(step.binding),
                server_version: None,
                capabilities: SourceCapabilities::read_only(),
                completeness: SavedListingCompleteness::Complete,
                checkpoint: None,
                projects: &projects,
                now_ms: 1_000,
            },
            projections: &projections,
            confirmed: &[],
            is_wanted,
        })
    }

    fn generation(index: &SqliteIndex) -> String {
        index.source_stream("todo").unwrap().unwrap().generation
    }

    fn checkpoint(index: &SqliteIndex) -> Vec<u8> {
        let stream = index.source_stream("todo").unwrap().unwrap();
        stream.checkpoint.unwrap_or_default()
    }

    fn titles(index: &SqliteIndex, project: &str) -> Vec<String> {
        index
            .list_cached_tasks(project)
            .unwrap()
            .into_iter()
            .map(|task| task.title)
            .collect()
    }

    fn started() -> SqliteIndex {
        let index = SqliteIndex::open_in_memory().unwrap();
        let first = Step {
            binding: ALPHA,
            seen: None,
            checkpoint: "c1",
            projects: &[("a", &["t-01", "t-02"]), ("b", &["t-03"])],
        };
        assert_eq!(
            try_commit(&index, first).unwrap(),
            StreamCommitOutcome::Committed
        );
        index
    }

    fn move_to_b(seen: &str) -> Step<'_> {
        Step {
            binding: ALPHA,
            seen: Some(seen),
            checkpoint: "c2",
            projects: &[("a", &["t-02"]), ("b", &["t-01", "t-03"])],
        }
    }

    #[test]
    fn a_move_between_projects_is_visible_together_with_its_checkpoint() {
        let index = started();

        try_commit(&index, move_to_b(&generation(&index))).unwrap();

        assert_eq!(titles(&index, "todo/a"), ["t-02"]);
        assert_eq!(titles(&index, "todo/b"), ["t-01", "t-03"]);
        assert_eq!(checkpoint(&index), b"c2");
        assert_eq!(index.last_sync("todo/b").unwrap(), Some(1_000));
    }

    #[test]
    fn a_failure_at_the_last_write_leaves_every_project_and_the_checkpoint_as_they_were() {
        let index = started();
        let seen = generation(&index);
        index
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER stop BEFORE INSERT ON source_streams
                 BEGIN SELECT RAISE(ABORT, 'stopped'); END;",
            )
            .unwrap();

        let error = try_commit(&index, move_to_b(&seen)).unwrap_err();

        assert!(error.to_string().contains("stopped"), "{error}");
        assert_eq!(titles(&index, "todo/a"), ["t-01", "t-02"]);
        assert_eq!(titles(&index, "todo/b"), ["t-03"]);
        assert_eq!(checkpoint(&index), b"c1");
        assert_eq!(generation(&index), seen);
    }

    #[test]
    fn a_task_leaves_a_project_the_commit_does_not_rewrite() {
        let index = started();
        let seen = generation(&index);
        let step = Step {
            projects: &[("b", &["t-01", "t-03"])],
            ..move_to_b(&seen)
        };

        try_commit(&index, step).unwrap();

        assert_eq!(titles(&index, "todo/a"), ["t-02"]);
    }

    #[test]
    fn a_project_that_lost_a_task_without_being_rewritten_no_longer_counts_as_current() {
        let index = started();
        let seen = generation(&index);
        let step = Step {
            projects: &[("b", &["t-01", "t-03"])],
            ..move_to_b(&seen)
        };

        try_commit(&index, step).unwrap();

        assert_eq!(index.cursor("todo/a").unwrap(), None);
        assert_eq!(
            index.cursor("todo/b").unwrap(),
            Some(Cursor(b"c2".to_vec()))
        );
    }

    #[test]
    fn two_first_syncs_at_once_keep_the_one_that_finished_first() {
        let index = started();
        let late = Step {
            binding: ALPHA,
            seen: None,
            checkpoint: "c0",
            projects: &[("a", &["t-09"])],
        };

        assert_eq!(
            try_commit(&index, late).unwrap(),
            StreamCommitOutcome::Superseded
        );
        assert_eq!(titles(&index, "todo/a"), ["t-01", "t-02"]);
        assert_eq!(checkpoint(&index), b"c1");
    }

    #[test]
    fn a_checkpoint_value_that_comes_back_does_not_admit_an_older_request() {
        let index = started();
        let old = generation(&index);
        try_commit(&index, move_to_b(&old)).unwrap();
        let back = generation(&index);
        let again = Step {
            checkpoint: "c1",
            ..move_to_b(&back)
        };
        try_commit(&index, again).unwrap();
        assert_eq!(checkpoint(&index), b"c1");

        assert_eq!(
            try_commit(&index, move_to_b(&old)).unwrap(),
            StreamCommitOutcome::Superseded
        );
    }

    #[test]
    fn another_account_replaces_the_records_of_the_one_before() {
        let index = started();
        let seen = generation(&index);
        let beta = Step {
            binding: BETA,
            seen: Some(&seen),
            checkpoint: "b1",
            projects: &[("a", &["t-01"])],
        };

        try_commit(&index, beta).unwrap();

        let stream = index.source_stream("todo").unwrap().unwrap();
        assert_eq!(stream.binding, BETA);
        let ids: Vec<_> = stream.records.iter().map(|r| &r.provider_id).collect();
        assert_eq!(ids, ["t-01"]);
        assert_eq!(titles(&index, "todo/a"), ["t-01"]);
    }

    #[test]
    fn a_request_from_the_previous_account_is_superseded() {
        let index = started();
        let seen = generation(&index);
        let beta = Step {
            binding: BETA,
            seen: Some(&seen),
            checkpoint: "b1",
            projects: &[("a", &["t-07"])],
        };
        try_commit(&index, beta).unwrap();

        assert_eq!(
            try_commit(&index, move_to_b(&seen)).unwrap(),
            StreamCommitOutcome::Superseded
        );
        assert_eq!(titles(&index, "todo/a"), ["t-07"]);
    }

    #[test]
    fn forgetting_a_project_drops_its_records_and_the_checkpoint() {
        let index = started();
        let seen = generation(&index);

        index.forget_listed("todo", "a").unwrap();

        let stream = index.source_stream("todo").unwrap().unwrap();
        let ids: Vec<_> = stream.records.iter().map(|r| &r.provider_id).collect();
        assert_eq!(ids, ["t-03"]);
        assert_eq!(stream.checkpoint, None);
        assert_eq!(
            try_commit(&index, move_to_b(&seen)).unwrap(),
            StreamCommitOutcome::Superseded
        );
    }

    #[test]
    fn nothing_is_written_for_a_source_that_was_changed_meanwhile() {
        let index = started();
        let seen = generation(&index);

        let outcome = commit_if(&index, move_to_b(&seen), &|| false).unwrap();

        assert_eq!(outcome, StreamCommitOutcome::Unwanted);
        assert_eq!(titles(&index, "todo/a"), ["t-01", "t-02"]);
        assert_eq!(checkpoint(&index), b"c1");
    }

    #[test]
    fn forgetting_a_source_drops_its_stream() {
        let index = started();

        index.forget_listing("todo").unwrap();

        assert_eq!(index.source_stream("todo").unwrap(), None);
    }

    #[test]
    fn a_wait_outlasts_a_commit_and_a_shorter_wait() {
        let index = started();
        index.extend_source_wait(ALPHA, 5_000, 9_000).unwrap();

        index.extend_source_wait(ALPHA, 3_000, 9_000).unwrap();
        try_commit(&index, move_to_b(&generation(&index))).unwrap();

        assert_eq!(index.source_wait(ALPHA).unwrap(), Some(5_000));
        assert_eq!(index.source_wait(BETA).unwrap(), None);
    }

    #[test]
    fn a_wait_from_a_wrong_clock_is_replaced() {
        let index = started();
        index.extend_source_wait(ALPHA, 90_000, 99_000).unwrap();

        index.extend_source_wait(ALPHA, 3_000, 9_000).unwrap();

        assert_eq!(index.source_wait(ALPHA).unwrap(), Some(3_000));
    }

    #[test]
    fn an_index_from_before_streams_gets_their_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index.db");
        SqliteIndex::open(&path)
            .unwrap()
            .conn
            .execute_batch(
                "DROP TABLE source_streams; DROP TABLE source_stream_records;
                 DROP TABLE source_waits;",
            )
            .unwrap();

        let index = SqliteIndex::open(&path).unwrap();
        let first = Step {
            binding: ALPHA,
            seen: None,
            checkpoint: "c1",
            projects: &[("a", &["t-01"])],
        };
        try_commit(&index, first).unwrap();

        assert_eq!(titles(&index, "todo/a"), ["t-01"]);
    }
}
