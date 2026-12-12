//! Reads superseded graph index paths and upgrades older history indexes at open or upgrade using
//! the store's path checks, the history store, database paths, errors, locks, state directory access
//! and extraction contracts.
//!
//! Only the store imports this unit (STD-02 §R44). A reader or upgrade here is
//! deleted once no supported version can still produce its input (STD-02 §R17).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use git2::Repository;
use orbit_graph_extract::history::{
    CHANGE_EXTRACTOR_VERSION, DELIVERY_IMPORT_SCHEMA_VERSION, DeliveredChange, extract_delivery,
    repository_identity_without_credentials,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::history::{
    CONTRACT_VERSIONS, HistoryIndex, HistoryLock, HistoryScope, has_line_lengths, insert_delivery,
    redact_symbol_signatures, scope_version_key, without_line_lengths,
};
use super::{GitContext, existing_index_dir, existing_physical_db, open_observational};
use crate::db_path::sanitize_branch_for_filename;
use crate::lock::{self, FileLockGuard};
use crate::{EXTRACTOR_VERSION, GraphDbPath, GraphError};

/// Previous schema version whose payloads can be re-inserted without re-extraction.
pub(super) const PREVIOUS_HISTORY_INDEX_SCHEMA_VERSION: u32 = 4;

/// `history_meta` key recording that the one-time previous-schema copy was attempted.
pub(super) const LEGACY_COPY_META_KEY: &str = "legacy_copy";

/// A committed identity rewrite is not complete until old SQLite pages are purged.
pub(super) const ORIGIN_PURGE_META_KEY: &str = "origin_identity_purge_pending";

// --- Graph index paths written before branch names were hashed ---

/// The filename written before branch names gained a collision-resistant
/// identity. Callers may reuse it only after checking its stored branch.
pub(super) fn legacy_db_path(
    worktree_root: &Path,
    branch: &str,
    extractor_version: u32,
) -> PathBuf {
    worktree_root.join(".orbit-graph").join(format!(
        "{}.{}.db",
        sanitize_branch_for_filename(branch),
        extractor_version
    ))
}

/// Reuse a pre-hash database only when its stored branch is exactly the
/// requested branch. A collision belongs to another branch and is ignored;
/// a writer can then create the new, unambiguous database.
pub(super) fn existing_legacy_db_path_for_branch(
    worktree_root: &Path,
    branch: &str,
) -> Result<Option<GraphDbPath>, GraphError> {
    if branch == "HEAD" {
        return Ok(None);
    }
    let path = legacy_db_path(worktree_root, branch, EXTRACTOR_VERSION);
    // The old unbounded sanitizer could exceed a filesystem component limit.
    // Such a legacy file could never have been created on a normal filesystem.
    if path
        .file_name()
        .is_some_and(|name| name.to_string_lossy().len() > 255)
    {
        return Ok(None);
    }
    let Some(physical) = existing_physical_db(worktree_root, &path)? else {
        return Ok(None);
    };
    let conn = open_observational(&physical, "inspect legacy graph branch")?;
    let stored: Option<String> = conn
        .query_row("SELECT value FROM meta WHERE key = 'branch'", [], |row| {
            row.get(0)
        })
        .optional()
        .map_err(|source| GraphError::sqlite("read legacy graph branch", source))?;
    Ok((stored.as_deref() == Some(branch))
        .then(|| GraphDbPath::new(path, branch.to_string(), EXTRACTOR_VERSION)))
}

pub(super) fn existing_legacy_db_path(
    worktree_root: &Path,
    git: &GitContext,
    writer: bool,
) -> Result<Option<GraphDbPath>, GraphError> {
    if existing_physical_db(worktree_root, git.db_path(worktree_root).path())?.is_some() {
        return Ok(None);
    }
    // Writer path selection also reads identity. Keep pure path/read queries
    // observational, but protect a writer's legacy lookup from checkpoints.
    let physical = existing_index_dir(worktree_root, git.db_path(worktree_root).path())?;
    let _observation = if writer {
        physical
            .map(|dir| {
                FileLockGuard::acquire_directory(
                    &dir,
                    lock::lock_timeout(),
                    "lock graph identity observation",
                )
            })
            .transpose()?
    } else {
        None
    };
    existing_legacy_db_path_for_branch(worktree_root, &git.branch)
}

// --- History index upgrades ---

/// Bring a history index with a current schema up to date as a writer opens
/// it: finish a pending identity purge, copy a previous-schema index into an
/// empty one and move credential-bearing scopes. The caller holds the history
/// lock and validates the versions afterwards.
pub(super) fn upgrade_on_open(
    index: &HistoryIndex,
    conn: &mut Connection,
) -> Result<(), GraphError> {
    if read_pending_identity_purge(conn)? {
        finish_identity_purge(conn)?;
    }
    if credentialed_repositories(index, conn)?.is_empty() {
        index.validate_versions(conn)?;
    } else {
        index.refuse_unsupported_contracts(conn)?;
    }
    copy_previous_schema_once(index, conn)?;
    migrate_credentialed_scopes(index, conn)
}

/// Populate a fresh index from a compatible previous-schema database once.
///
/// Schema v5 adds caller-supplied snapshot rows, so v4 delivery payloads (which
/// include externally verified imports that `history rebuild` cannot
/// recreate) are re-inserted unchanged and their lineage derived on insert.
/// The previous database is read, never modified. The attempt is recorded
/// in `history_meta` so it runs at most once per database, and it is skipped
/// when the new index already holds any scope or delivery.
fn copy_previous_schema_once(
    index: &HistoryIndex,
    conn: &mut Connection,
) -> Result<(), GraphError> {
    // Decide and act inside one IMMEDIATE transaction (in addition to the
    // sidecar lock held by `open`), so concurrent openers of an empty index
    // cannot both pass the checks and copy twice.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|source| GraphError::sqlite("begin history legacy copy", source))?;
    let attempted: Option<String> = tx
        .query_row(
            "SELECT value FROM history_meta WHERE key=?1",
            [LEGACY_COPY_META_KEY],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| GraphError::sqlite("read history legacy copy state", source))?;
    if attempted.is_some() {
        return Ok(());
    }
    let populated: i64 = tx
        .query_row(
            "SELECT (SELECT count(*) FROM history_deliveries) + (SELECT count(*) FROM history_scopes)",
            [],
            |row| row.get(0),
        )
        .map_err(|source| GraphError::sqlite("check history legacy copy target", source))?;
    let previous = index.database_path().with_file_name(format!(
        "change-history.{PREVIOUS_HISTORY_INDEX_SCHEMA_VERSION}.sqlite3"
    ));
    let outcome = if populated > 0 {
        "skipped: index already populated".to_string()
    } else if !crate::state_dir::check_state_file(previous.as_path())? {
        "skipped: no previous index".to_string()
    } else {
        match read_previous_schema(previous.as_path())? {
            Some((scopes, deliveries)) => {
                for change in &deliveries {
                    insert_delivery(&tx, change)?;
                }
                for (repository, branch, scope) in &scopes {
                    tx.execute(
                        "INSERT INTO history_scopes(repository,landing_branch,cursor,bootstrap_tip,bootstrap_frontier) VALUES(?1,?2,?3,?4,?5)",
                        params![repository, branch, scope.cursor, scope.bootstrap_tip, scope.bootstrap_frontier],
                    )
                    .map_err(|source| GraphError::sqlite("copy history scope", source))?;
                }
                format!(
                    "copied {} deliveries and {} scopes from schema {PREVIOUS_HISTORY_INDEX_SCHEMA_VERSION}",
                    deliveries.len(),
                    scopes.len()
                )
            }
            None => "skipped: previous index has incompatible versions".to_string(),
        }
    };
    record_legacy_copy(&tx, outcome.as_str())?;
    tx.commit()
        .map_err(|source| GraphError::sqlite("commit history legacy copy", source))
}

type PreviousSchemaContents = (Vec<(String, String, HistoryScope)>, Vec<DeliveredChange>);

/// Read every scope and delivery payload from a previous-schema database whose
/// extractor and import contracts match the running binary. Returns `None`
/// when the versions differ, so the caller records a skipped copy instead of
/// importing payloads with a different meaning.
fn read_previous_schema(path: &Path) -> Result<Option<PreviousSchemaContents>, GraphError> {
    let _lock = HistoryLock::acquire(path, "history legacy copy")?;
    let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|source| GraphError::sqlite("open previous history index", source))?;
    conn.pragma_update(None, "busy_timeout", 5_000)
        .map_err(|source| GraphError::sqlite("set previous history busy timeout", source))?;
    for (key, expected) in [
        ("schema_version", PREVIOUS_HISTORY_INDEX_SCHEMA_VERSION),
        ("extractor_version", CHANGE_EXTRACTOR_VERSION),
        ("import_schema_version", DELIVERY_IMPORT_SCHEMA_VERSION),
    ] {
        let actual: Option<String> = conn
            .query_row(
                "SELECT value FROM history_meta WHERE key=?1",
                [key],
                |row| row.get(0),
            )
            .optional()
            .map_err(|source| GraphError::sqlite("read previous history version", source))?;
        if actual != Some(expected.to_string()) {
            return Ok(None);
        }
    }
    let mut scopes_stmt = conn
        .prepare("SELECT repository,landing_branch,cursor,bootstrap_tip,bootstrap_frontier FROM history_scopes ORDER BY repository, landing_branch")
        .map_err(|source| GraphError::sqlite("prepare previous history scopes", source))?;
    let scopes = scopes_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                HistoryScope {
                    cursor: row.get(2)?,
                    bootstrap_tip: row.get(3)?,
                    bootstrap_frontier: row.get(4)?,
                },
            ))
        })
        .map_err(|source| GraphError::sqlite("query previous history scopes", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| GraphError::sqlite("read previous history scope", source))?;
    let mut deliveries_stmt = conn
        .prepare("SELECT payload_json FROM history_deliveries ORDER BY repository, landing_branch, delivery_id")
        .map_err(|source| GraphError::sqlite("prepare previous history deliveries", source))?;
    let payloads = deliveries_stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| GraphError::sqlite("query previous history deliveries", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| GraphError::sqlite("read previous history delivery", source))?;
    let deliveries = payloads
        .iter()
        .map(|payload| {
            serde_json::from_str(payload.as_str()).map_err(|error| {
                GraphError::invalid_data("decode previous history delivery", error.to_string())
            })
        })
        .collect::<Result<Vec<DeliveredChange>, _>>()?;
    Ok(Some((scopes, deliveries)))
}

fn record_legacy_copy(conn: &Connection, outcome: &str) -> Result<(), GraphError> {
    conn.execute(
        "INSERT OR REPLACE INTO history_meta(key,value) VALUES(?1,?2)",
        params![LEGACY_COPY_META_KEY, outcome],
    )
    .map(drop)
    .map_err(|source| GraphError::sqlite("record history legacy copy", source))
}

fn credentialed_repositories(
    index: &HistoryIndex,
    conn: &Connection,
) -> Result<Vec<String>, GraphError> {
    let mut stmt = conn
        .prepare(
            "SELECT repository FROM history_scopes UNION SELECT repository FROM history_deliveries",
        )
        .map_err(|source| GraphError::sqlite("prepare legacy history identities", source))?;
    let repositories = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|source| GraphError::sqlite("query legacy history identities", source))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| GraphError::sqlite("read legacy history identities", source))?;
    Ok(repositories
        .into_iter()
        .filter(|repository| {
            repository.as_str() != index.repository()
                && repository_identity_without_credentials(repository) == index.repository()
        })
        .collect())
}

pub(super) fn refuse_credentialed_scope(
    index: &HistoryIndex,
    conn: &Connection,
) -> Result<(), GraphError> {
    if read_pending_identity_purge(conn)? {
        return Err(GraphError::invalid_data(
            "open history index",
            "history identity purge is pending; close readers and run `orbit-graph history sync` before reading status",
        ));
    }
    if credentialed_repositories(index, conn)?.is_empty() {
        return Ok(());
    }
    Err(GraphError::invalid_data(
        "open history index",
        "a legacy credential-bearing history scope exists; run `orbit-graph history sync --branch <branch>` to migrate it before reading status",
    ))
}

/// Move legacy origin-keyed data to the credential-free identity. Reinsert
/// payloads so every derived table and serialized envelope uses the new key.
/// A collision is refused before writing: merging independently indexed
/// scopes could silently discard verified imports or cursor progress.
pub(super) fn migrate_credentialed_scopes(
    index: &HistoryIndex,
    conn: &mut Connection,
) -> Result<(), GraphError> {
    let legacy = credentialed_repositories(index, conn)?;
    if legacy.is_empty() {
        return finish_identity_purge(conn);
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|source| GraphError::sqlite("begin history identity migration", source))?;
    let mut branches = BTreeSet::new();
    for repository in &legacy {
        let mut stmt = tx
            .prepare("SELECT landing_branch FROM history_scopes WHERE repository=?1 UNION SELECT landing_branch FROM history_deliveries WHERE repository=?1")
            .map_err(|source| GraphError::sqlite("prepare legacy history branches", source))?;
        let source_branches = stmt
            .query_map([repository], |row| row.get::<_, String>(0))
            .map_err(|source| GraphError::sqlite("query legacy history branches", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| GraphError::sqlite("read legacy history branches", source))?;
        for branch in source_branches {
            let existing: i64 = tx
                .query_row(
                    "SELECT (SELECT count(*) FROM history_scopes WHERE repository=?1 AND landing_branch=?2) + (SELECT count(*) FROM history_deliveries WHERE repository=?1 AND landing_branch=?2)",
                    params![index.repository(), branch],
                    |row| row.get(0),
                )
                .map_err(|source| GraphError::sqlite("check history identity collision", source))?;
            if existing != 0 || !branches.insert(branch) {
                return Err(GraphError::invalid_data(
                    "migrate history identity",
                    "credential-free history scopes collide; back up the index and original verified-delivery envelopes, move the old index out of .orbit-graph, then run history sync and reimport envelopes with credential-free repository identities",
                ));
            }
        }
    }

    for repository in &legacy {
        let mut stmt = tx
            .prepare("SELECT payload_json FROM history_deliveries WHERE repository=?1 ORDER BY landing_branch, delivery_id")
            .map_err(|source| GraphError::sqlite("prepare legacy history deliveries", source))?;
        let payloads = stmt
            .query_map([repository], |row| row.get::<_, String>(0))
            .map_err(|source| GraphError::sqlite("query legacy history deliveries", source))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| GraphError::sqlite("read legacy history deliveries", source))?;
        for payload in payloads {
            let mut change: DeliveredChange = serde_json::from_str(&payload).map_err(|_| {
                GraphError::invalid_data(
                    "migrate history identity",
                    "invalid legacy delivery payload; index left unchanged",
                )
            })?;
            change.delivery.repository = index.repository().to_string();
            insert_delivery(&tx, &change)?;
        }
        tx.execute(
            "INSERT INTO history_scopes(repository,landing_branch,cursor,bootstrap_tip,bootstrap_frontier) SELECT ?1,landing_branch,cursor,bootstrap_tip,bootstrap_frontier FROM history_scopes WHERE repository=?2",
            params![index.repository(), repository],
        )
        .map_err(|source| GraphError::sqlite("copy legacy history cursors", source))?;
        for (key, _) in CONTRACT_VERSIONS {
            let prefix = format!("{key}@");
            let mut stmt = tx
                .prepare("SELECT key,value FROM history_meta WHERE key LIKE ?1")
                .map_err(|source| {
                    GraphError::sqlite("prepare legacy history scope versions", source)
                })?;
            let rows = stmt
                .query_map([format!("{prefix}%")], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|source| {
                    GraphError::sqlite("query legacy history scope versions", source)
                })?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|source| {
                    GraphError::sqlite("read legacy history scope versions", source)
                })?;
            for (old_key, value) in rows {
                let Some(branch) = branches
                    .iter()
                    .find(|branch| old_key == scope_version_key(key, repository, branch))
                else {
                    continue;
                };
                tx.execute(
                    "INSERT INTO history_meta(key,value) VALUES(?1,?2)",
                    params![scope_version_key(key, index.repository(), branch), value],
                )
                .map_err(|source| {
                    GraphError::sqlite("copy legacy history scope version", source)
                })?;
                tx.execute("DELETE FROM history_meta WHERE key=?1", [old_key])
                    .map_err(|source| {
                        GraphError::sqlite("delete legacy history scope version", source)
                    })?;
            }
        }
        tx.execute(
            "DELETE FROM history_deliveries WHERE repository=?1",
            [repository],
        )
        .map_err(|source| GraphError::sqlite("delete legacy history deliveries", source))?;
        tx.execute(
            "DELETE FROM history_scopes WHERE repository=?1",
            [repository],
        )
        .map_err(|source| GraphError::sqlite("delete legacy history scopes", source))?;
    }
    tx.execute(
        "INSERT INTO history_meta(key,value) VALUES(?1,'pending') ON CONFLICT(key) DO UPDATE SET value=excluded.value",
        [ORIGIN_PURGE_META_KEY],
    )
    .map_err(|source| GraphError::sqlite("record history identity purge", source))?;
    tx.commit()
        .map_err(|source| GraphError::sqlite("commit history identity migration", source))?;
    finish_identity_purge(conn)
}

fn finish_identity_purge(conn: &Connection) -> Result<(), GraphError> {
    if !read_pending_identity_purge(conn)? {
        return Ok(());
    }
    // Repack the database and truncate WAL pages that held the old origin.
    conn.execute_batch("VACUUM")
        .map_err(|source| GraphError::sqlite("purge legacy history identity", source))?;
    let busy: i64 = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(|source| GraphError::sqlite("checkpoint history identity migration", source))?;
    if busy != 0 {
        return Err(GraphError::invalid_data(
            "checkpoint history identity migration",
            "a reader prevented purging the old history WAL; close readers and reopen the index",
        ));
    }
    conn.execute(
        "DELETE FROM history_meta WHERE key=?1",
        [ORIGIN_PURGE_META_KEY],
    )
    .map_err(|source| GraphError::sqlite("complete history identity purge", source))?;
    Ok(())
}

fn read_pending_identity_purge(conn: &Connection) -> Result<bool, GraphError> {
    conn.query_row(
        "SELECT 1 FROM history_meta WHERE key=?1",
        [ORIGIN_PURGE_META_KEY],
        |row| row.get::<_, i64>(0),
    )
    .optional()
    .map(|value| value.is_some())
    .map_err(|source| GraphError::sqlite("read history identity purge state", source))
}

/// Fill in the line lengths of at most `limit` stored deliveries recorded
/// before they were extracted, by re-extracting each delivery's recorded
/// sides from Git. A delivery whose commits are gone from the local clone,
/// or whose re-extraction differs from the stored record in anything but
/// the line lengths, is left as it is and counted as missing. Returns the
/// deliveries filled and those still missing.
pub(super) fn backfill_line_lengths(
    index: &HistoryIndex,
    repo: &Repository,
    limit: usize,
) -> Result<(usize, usize), GraphError> {
    let pending = index
        .deliveries()?
        .into_iter()
        .filter(|change| !has_line_lengths(change.files.as_slice()))
        .collect::<Vec<_>>();
    let mut filled = Vec::new();
    for stored in pending.iter().take(limit) {
        let Ok(mut fresh) = extract_delivery(repo, stored.delivery.clone()) else {
            continue;
        };
        redact_symbol_signatures(&mut fresh);
        if without_line_lengths(fresh.files.as_slice())
            != without_line_lengths(stored.files.as_slice())
        {
            continue;
        }
        let mut updated = stored.clone();
        updated.files = fresh.files;
        filled.push(updated);
    }
    if filled.is_empty() {
        return Ok((0, pending.len()));
    }
    let _lock = HistoryLock::acquire(index.database_path(), "history line-length backfill")?;
    let mut conn = index.open_connection()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|source| GraphError::sqlite("begin history line-length backfill", source))?;
    let mut written = 0;
    for change in &filled {
        let payload = serde_json::to_string(change).map_err(|error| {
            GraphError::invalid_data("encode backfilled history delivery", error.to_string())
        })?;
        written += tx
            .execute(
                "UPDATE history_deliveries SET payload_json=?4 WHERE repository=?1 AND landing_branch=?2 AND delivery_id=?3",
                params![
                    index.repository(),
                    index.landing_branch(),
                    change.delivery.delivery_id,
                    payload
                ],
            )
            .map_err(|source| GraphError::sqlite("write backfilled history delivery", source))?;
    }
    tx.commit()
        .map_err(|source| GraphError::sqlite("commit history line-length backfill", source))?;
    Ok((written, pending.len() - written))
}
