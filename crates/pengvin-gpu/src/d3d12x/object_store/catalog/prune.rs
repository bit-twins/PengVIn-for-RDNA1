use std::collections::HashSet;
use std::path::Path;

use rusqlite::{Connection, TransactionBehavior, params};

use super::{Key, ObjectStore, connect, hex_32, valid_root};

const ROOTS: &str = "SELECT root FROM binaries WHERE key=?";
const MODULES: &str = "SELECT recipe,signature FROM translations WHERE digest=?";
const DROP_BINARY: &str = "DELETE FROM binaries WHERE root=? AND key=?";
const DROP_MODULE: &str = "DELETE FROM translations WHERE recipe=? AND signature=? AND digest=?";
const BATCH: usize = 64;
const WRITE_BATCH: usize = 8;

enum Missing {
    Binary(String, Key),
    Module(Key, Key, Key),
}

fn module_path(base: &Path, key: &Key) -> std::path::PathBuf {
    let hex = hex_32(key);
    base.join("translations-v1")
        .join(&hex[..2])
        .join(format!("{hex}.zst"))
}

// No write transaction here. Only definite absence is actionable (not EACCES/EIO).
fn plan(db: &Connection, base: &Path, keys: &[Key]) -> rusqlite::Result<Vec<Missing>> {
    let mut rows = Vec::new();
    let mut roots = db.prepare_cached(ROOTS)?;
    let mut modules = db.prepare_cached(MODULES)?;
    for key in keys {
        let candidates = roots.query_map([key], |r| r.get::<_, String>(0))?;
        for root in candidates {
            let root = root?;
            if valid_root(&root)
                && matches!(
                    ObjectStore::entry_path_in(&base.join(&root), key).try_exists(),
                    Ok(false)
                )
            {
                rows.push(Missing::Binary(root, *key));
            }
        }
        if matches!(module_path(base, key).try_exists(), Ok(false)) {
            for pair in modules.query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))? {
                let (recipe, signature) = pair?;
                rows.push(Missing::Module(recipe, signature, *key));
            }
        }
    }
    Ok(rows)
}

// Indexed enumeration and the first probe run outside the write transaction. A saver
// publishes its file before it registers the row; recheck only deletion candidates
// while holding IMMEDIATE, so a save on either side of the probe wins. data_version
// alone cannot detect an identical same-second UPSERT. Bound both rechecks and primary-
// key deletes per writer, even if one digest has thousands of referencing recipes.
fn apply(db: &mut Connection, base: &Path, rows: &[Missing]) -> rusqlite::Result<()> {
    for chunk in rows.chunks(WRITE_BATCH) {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut binary = tx.prepare_cached(DROP_BINARY)?;
            let mut module = tx.prepare_cached(DROP_MODULE)?;
            for row in chunk {
                match row {
                    Missing::Binary(root, key) => {
                        if matches!(
                            ObjectStore::entry_path_in(&base.join(root), key).try_exists(),
                            Ok(false)
                        ) {
                            binary.execute(params![root, key])?;
                        }
                    }
                    Missing::Module(recipe, signature, digest) => {
                        if matches!(module_path(base, digest).try_exists(), Ok(false)) {
                            module.execute(params![recipe, signature, digest])?;
                        }
                    }
                }
            }
        }
        tx.commit()?;
    }
    Ok(())
}

pub(in super::super) fn discard_missing(base: &Path, removed: &HashSet<Key>) {
    if removed.is_empty() {
        return;
    }
    let discard = || -> rusqlite::Result<()> {
        let mut db = connect(base)?;
        let mut keys = removed.iter().copied();
        loop {
            let chunk: Vec<_> = keys.by_ref().take(BATCH).collect();
            if chunk.is_empty() {
                return Ok(());
            }
            let rows = plan(&db, base, &chunk)?;
            apply(&mut db, base, &rows)?;
        }
    };
    if let Err(why) = discard() {
        tracing::debug!(%why, "shader prune metadata cleanup incomplete");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    const OLD: &str = "v2-aaaaaaaaaaaaaaaa";
    const LIVE: &str = "v2-bbbbbbbbbbbbbbbb";

    fn bin(db: &Connection, root: &str, key: &Key) {
        db.execute(
            "INSERT OR REPLACE INTO binaries(root,key,digest) VALUES (?,?,?)",
            params![root, key, key],
        )
        .unwrap();
    }

    fn translation(db: &Connection, recipe: &Key, digest: &Key) {
        db.execute(
            "INSERT OR REPLACE INTO translations(recipe,signature,digest) VALUES (?,?,?)",
            params![recipe, recipe, digest],
        )
        .unwrap();
    }

    fn save(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, b"payload").unwrap();
    }

    fn count(db: &Connection, table: &str) -> i64 {
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn exact_lookup_uses_index_after_migration() {
        let base = tempdir().unwrap();
        let old = connect(base.path()).unwrap();
        old.execute_batch("DROP INDEX binaries_by_key").unwrap();
        bin(&old, OLD, &[1; 32]);
        drop(old);
        let db = connect(base.path()).unwrap();
        let detail: String = db
            .query_row(&format!("EXPLAIN QUERY PLAN {ROOTS}"), [[1u8; 32]], |r| {
                r.get(3)
            })
            .unwrap();
        assert!(
            detail.contains("SEARCH") && detail.contains("binaries_by_key"),
            "{detail}"
        );
        assert_eq!(count(&db, "binaries"), 1);
    }

    #[test]
    fn concurrent_save_is_not_discarded_even_with_identical_rows() {
        let base = tempdir().unwrap();
        let mut prune = connect(base.path()).unwrap();
        let mut writer = connect(base.path()).unwrap();
        let key = [1; 32];
        bin(&writer, OLD, &key);
        translation(&writer, &key, &key);
        let planned = plan(&prune, base.path(), &[key]).unwrap();
        assert_eq!(planned.len(), 2);
        // Hold a separate WAL writer while the pruner is about to apply stale decisions.
        let tx = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        save(&ObjectStore::entry_path_in(&base.path().join(OLD), &key));
        save(&module_path(base.path(), &key));
        bin(&tx, OLD, &key);
        translation(&tx, &key, &key);
        let path = base.path().to_owned();
        std::thread::scope(|s| {
            let (started, ready) = std::sync::mpsc::sync_channel(0);
            let cleanup = s.spawn(move || {
                started.send(()).unwrap();
                apply(&mut prune, &path, &planned).unwrap();
            });
            ready.recv().unwrap();
            tx.commit().unwrap();
            cleanup.join().unwrap();
        });
        discard_missing(base.path(), &HashSet::from([key]));
        assert_eq!(
            (count(&writer, "binaries"), count(&writer, "translations")),
            (1, 1)
        );
    }

    #[test]
    fn multi_batch_prune_preserves_live_sibling_and_referenced_recipes() {
        let base = tempdir().unwrap();
        let db = connect(base.path()).unwrap();
        let mut keys = HashSet::new();
        for i in 0..=BATCH {
            let key = [i as u8; 32];
            keys.insert(key);
            bin(&db, OLD, &key);
            translation(&db, &key, &key);
        }
        let live = [0; 32];
        bin(&db, LIVE, &live);
        save(&ObjectStore::entry_path_in(&base.path().join(LIVE), &live));
        save(&module_path(base.path(), &live));
        translation(&db, &[0xff; 32], &live);
        discard_missing(base.path(), &keys);
        assert_eq!((count(&db, "binaries"), count(&db, "translations")), (1, 2));
        assert_eq!(
            db.query_row("SELECT root FROM binaries", [], |r| r.get::<_, String>(0))
                .unwrap(),
            LIVE
        );
    }
}
