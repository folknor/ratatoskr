use std::future::Future;
use std::pin::Pin;

use bifrost_sync::{
    CheckpointStore, CheckpointTransition, DebtLedger, Error, decode_envelope, decode_ledger,
    encode_envelope, encode_ledger,
};
use bifrost_types::{
    AccountId, BackfillCheckpoint, ChangeCursor, Checkpoint, CursorScope, ObjectType,
};
use db::db::{ReadDbState, WriterPool, params};

pub(crate) const BACKFILL_COMPLETION_PARTITION: &[u8] = b"complete";

#[derive(Clone)]
pub struct SqliteCheckpointStore {
    writer: WriterPool,
    reader: ReadDbState,
}

impl SqliteCheckpointStore {
    pub fn new(writer: WriterPool, reader: ReadDbState) -> Self {
        Self { writer, reader }
    }
}

impl CheckpointStore for SqliteCheckpointStore {
    fn apply_transition<'a>(
        &'a self,
        account: &'a AccountId,
        transition: CheckpointTransition,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let CheckpointTransition { checkpoint, ledger } = transition;
            let (kind, scope_key, partition_key, items_done, checkpoint_blob) = match checkpoint {
                Checkpoint::Change(cursor) => {
                    let scope_key = scope_to_key(&cursor.scope)?;
                    let blob = encode_envelope(&Checkpoint::Change(cursor));
                    ("change", scope_key, Vec::new(), 0, blob)
                }
                Checkpoint::Backfill(checkpoint) => {
                    let scope_key = scope_to_key(&checkpoint.scope)?;
                    let partition_key = checkpoint.partition.0.clone();
                    let items_done =
                        i64::try_from(checkpoint.progress.items_done).map_err(|_| {
                            Error::CheckpointStore(format!(
                                "backfill items_done {} exceeds sqlite integer range",
                                checkpoint.progress.items_done
                            ))
                        })?;
                    let blob = encode_envelope(&Checkpoint::Backfill(checkpoint));
                    ("backfill", scope_key, partition_key, items_done, blob)
                }
                _ => {
                    return Err(Error::CheckpointStore(
                        "unknown checkpoint variant in transition".to_string(),
                    ));
                }
            };
            // One transaction for both halves: apply_transition is bifrost's
            // atomic-write contract, and committing the checkpoint without the
            // ledger would record progress whose accepted debt a crash then
            // forgets - the exact degradation the durable ledger removes.
            let ledger_blob = encode_ledger(&ledger);
            let account_id = account.0.clone();
            self.writer
                .with_write_mapped(
                    move |conn| {
                        let tx = conn
                            .transaction()
                            .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        tx.execute(
                            "INSERT OR REPLACE INTO sync_cursors (
                                account_id, kind, scope_key, partition_key, items_done,
                                checkpoint_blob, updated_at
                             ) VALUES (
                                ?1, ?2, ?3, ?4, ?5, ?6, strftime('%s', 'now')
                             )",
                            params![
                                account_id,
                                kind,
                                scope_key,
                                partition_key,
                                items_done,
                                checkpoint_blob
                            ],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        tx.execute(
                            "INSERT OR REPLACE INTO sync_ledgers (
                                account_id, ledger_blob, updated_at
                             ) VALUES (?1, ?2, strftime('%s', 'now'))",
                            params![account_id, ledger_blob],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        tx.commit()
                            .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        Ok(())
                    },
                    Error::CheckpointStore,
                )
                .await
        })
    }

    /// Durable side of the engine's account-wide schema reset. Drops EVERY
    /// `sync_cursors` row of the account - change cursors and backfill rows of
    /// every scope, the `BACKFILL_COMPLETION_PARTITION` markers included - and
    /// writes the ledger, in one transaction. Addressed by the `account_id`
    /// column alone, so rows of scopes the engine no longer tracks go too:
    /// a surviving completion marker would skip the inventory walk that
    /// re-mints ids under the new schema. Other accounts are untouched.
    fn clear_account_checkpoints<'a>(
        &'a self,
        account: &'a AccountId,
        ledger: DebtLedger,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        let account_id = account.0.clone();
        Box::pin(async move {
            let ledger_blob = encode_ledger(&ledger);
            self.writer
                .with_write_mapped(
                    move |conn| {
                        let tx = conn
                            .transaction()
                            .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        tx.execute(
                            "DELETE FROM sync_cursors WHERE account_id = ?1",
                            params![account_id],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        tx.execute(
                            "INSERT OR REPLACE INTO sync_ledgers (
                                account_id, ledger_blob, updated_at
                             ) VALUES (?1, ?2, strftime('%s', 'now'))",
                            params![account_id, ledger_blob],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        tx.commit()
                            .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        Ok(())
                    },
                    Error::CheckpointStore,
                )
                .await
        })
    }

    fn put_ledger<'a>(
        &'a self,
        account: &'a AccountId,
        ledger: DebtLedger,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        let account_id = account.0.clone();
        Box::pin(async move {
            let ledger_blob = encode_ledger(&ledger);
            self.writer
                .with_write_mapped(
                    move |conn| {
                        conn.execute(
                            "INSERT OR REPLACE INTO sync_ledgers (
                                account_id, ledger_blob, updated_at
                             ) VALUES (?1, ?2, strftime('%s', 'now'))",
                            params![account_id, ledger_blob],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        Ok(())
                    },
                    Error::CheckpointStore,
                )
                .await
        })
    }

    fn get_ledger<'a>(
        &'a self,
        account: &'a AccountId,
    ) -> Pin<Box<dyn Future<Output = Result<DebtLedger, Error>> + Send + 'a>> {
        let account_id = account.0.clone();
        Box::pin(async move {
            let blob = self
                .reader
                .with_read_mapped(
                    move |conn| match conn.query_row(
                        "SELECT ledger_blob FROM sync_ledgers WHERE account_id = ?1",
                        params![account_id],
                        |row| row.get::<_, Vec<u8>>(0),
                    ) {
                        Ok(blob) => Ok(Some(blob)),
                        Err(db::db::ReadError::Sql(rusqlite::Error::QueryReturnedNoRows)) => {
                            Ok(None)
                        }
                        Err(error) => Err(Error::CheckpointStore(error.to_string())),
                    },
                    Error::CheckpointStore,
                )
                .await?;
            match blob {
                // A missing row is a genuinely fresh account: an empty ledger
                // permits completion only for a walk that itself reported
                // complete, so absent-as-default never invents coverage.
                None => Ok(DebtLedger::default()),
                // Decode failures (SchemaIncompatible included) propagate,
                // mirroring the checkpoint rows: a blob that exists but cannot
                // be read is engine-recovery input, not silently-empty state.
                Some(blob) => decode_ledger(&blob),
            }
        })
    }

    fn get_change_cursor<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ChangeCursor>, Error>> + Send + 'a>> {
        Box::pin(async move {
            let scope_key = scope_to_key(scope)?;
            let blob =
                select_change_blob(self.reader.clone(), account.0.clone(), scope_key).await?;
            let Some(blob) = blob else {
                return Ok(None);
            };
            match decode_envelope(&blob)? {
                Checkpoint::Change(cursor) => Ok(Some(cursor)),
                Checkpoint::Backfill(_) => Err(Error::CheckpointStore(
                    "sync_cursors change row decoded as backfill checkpoint".to_string(),
                )),
                _ => Err(Error::CheckpointStore(
                    "sync_cursors change row decoded as unknown checkpoint".to_string(),
                )),
            }
        })
    }

    fn get_backfill<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<Option<BackfillCheckpoint>, Error>> + Send + 'a>> {
        Box::pin(async move {
            let scope_key = scope_to_key(scope)?;
            let blob =
                select_latest_backfill_blob(self.reader.clone(), account.0.clone(), scope_key)
                    .await?;
            let Some(blob) = blob else {
                return Ok(None);
            };
            match decode_envelope(&blob)? {
                Checkpoint::Backfill(checkpoint) => Ok(Some(checkpoint)),
                Checkpoint::Change(_) => Err(Error::CheckpointStore(
                    "sync_cursors backfill row decoded as change cursor".to_string(),
                )),
                _ => Err(Error::CheckpointStore(
                    "sync_cursors backfill row decoded as unknown checkpoint".to_string(),
                )),
            }
        })
    }

    /// Durable side of the engine's cursor-clear (B3c § 4.5). The engine
    /// owns the `EngineDirective::RestartScope` / `SchemaIncompatible`
    /// dispatch and calls this to drop the poisoned change cursor so the next
    /// establish re-runs via inventory. This store method is unit-covered
    /// directly by `checkpoint_store_change_roundtrip` (puts then deletes then
    /// asserts the row is absent); the live end-to-end engine wire that drives
    /// this on a real reopen/recovery is exercised by the
    /// `jmap-oauth-recovery.lua` sync-harness gate. Per the § 4.5 feasibility
    /// hedge (review finding F6), seeding a sub-`MIN_MIGRATABLE` poison
    /// envelope to drive the engine-internal dispatch from a ratatoskr service
    /// test is not done here: `MIN_MIGRATABLE` is a bifrost-internal const not
    /// exposed at the frozen surface, so the documented store + recovery-gate
    /// coverage stands in for the bespoke `restart_scope_clears_durable_cursor`
    /// test.
    fn delete_change_cursor<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let scope_key = scope_to_key(scope)?;
            let account_id = account.0.clone();
            self.writer
                .with_write_mapped(
                    move |conn| {
                        conn.execute(
                            "DELETE FROM sync_cursors
                             WHERE account_id = ?1 AND kind = 'change' AND scope_key = ?2",
                            params![account_id, scope_key],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        Ok(())
                    },
                    Error::CheckpointStore,
                )
                .await
        })
    }

    /// Durable side of the engine's `SchemaIncompatible` recovery. Drops EVERY
    /// backfill row for `(account, scope)` - the `BACKFILL_COMPLETION_PARTITION`
    /// marker included, not just the in-progress partitions. The marker is the
    /// row that makes the next attach skip the inventory re-walk, and the
    /// re-walk is the only thing that re-mints ids under the new schema, so
    /// leaving it behind would pin the consumer to the disowned ids forever.
    ///
    /// Scoped strictly to the one `scope_key`: other scopes on the same account
    /// keep their backfill progress, since a schema bump on one scope says
    /// nothing about the rest. Routine `RestartScope` recovery deliberately does
    /// NOT reach this method - see `delete_change_cursor` for that path.
    fn delete_backfill<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        Box::pin(async move {
            let scope_key = scope_to_key(scope)?;
            let account_id = account.0.clone();
            self.writer
                .with_write_mapped(
                    move |conn| {
                        conn.execute(
                            "DELETE FROM sync_cursors
                             WHERE account_id = ?1 AND kind = 'backfill' AND scope_key = ?2",
                            params![account_id, scope_key],
                        )
                        .map_err(|error| Error::CheckpointStore(error.to_string()))?;
                        Ok(())
                    },
                    Error::CheckpointStore,
                )
                .await
        })
    }
}

async fn select_change_blob(
    reader: ReadDbState,
    account_id: String,
    scope_key: String,
) -> Result<Option<Vec<u8>>, Error> {
    reader
        .with_read_mapped(
            move |conn| match conn.query_row(
                "SELECT checkpoint_blob FROM sync_cursors
                     WHERE account_id = ?1 AND kind = 'change' AND scope_key = ?2",
                params![account_id, scope_key],
                |row| row.get::<_, Vec<u8>>(0),
            ) {
                Ok(blob) => Ok(Some(blob)),
                Err(db::db::ReadError::Sql(rusqlite::Error::QueryReturnedNoRows)) => Ok(None),
                Err(error) => Err(Error::CheckpointStore(error.to_string())),
            },
            Error::CheckpointStore,
        )
        .await
}

async fn select_latest_backfill_blob(
    reader: ReadDbState,
    account_id: String,
    scope_key: String,
) -> Result<Option<Vec<u8>>, Error> {
    reader
        .with_read_mapped(
            move |conn| match conn.query_row(
                "SELECT checkpoint_blob FROM sync_cursors
                     WHERE account_id = ?1 AND kind = 'backfill' AND scope_key = ?2
                     ORDER BY
                         CASE WHEN partition_key = ?3 THEN 1 ELSE 0 END DESC,
                         items_done DESC
                     LIMIT 1",
                params![account_id, scope_key, BACKFILL_COMPLETION_PARTITION],
                |row| row.get::<_, Vec<u8>>(0),
            ) {
                Ok(blob) => Ok(Some(blob)),
                Err(db::db::ReadError::Sql(rusqlite::Error::QueryReturnedNoRows)) => Ok(None),
                Err(error) => Err(Error::CheckpointStore(error.to_string())),
            },
            Error::CheckpointStore,
        )
        .await
}

fn scope_to_key(scope: &CursorScope) -> Result<String, Error> {
    match scope {
        CursorScope::Account => Ok("account".to_string()),
        CursorScope::Type(ty) => Ok(format!("type:{}", object_type_to_key(*ty)?)),
        CursorScope::Query(query) => Ok(format!("query:{}", encode_key_string(&query.0))),
        CursorScope::Folder(folder) => Ok(format!("folder:{}", encode_key_string(&folder.0))),
        CursorScope::FolderType { folder, ty } => Ok(format!(
            "foldertype:{}:{}",
            encode_key_string(&folder.0),
            object_type_to_key(*ty)?
        )),
        _ => Err(Error::CheckpointStore(
            "unknown cursor scope variant".to_string(),
        )),
    }
}

#[allow(dead_code)]
fn scope_from_key(key: &str) -> Result<CursorScope, Error> {
    if key == "account" {
        return Ok(CursorScope::Account);
    }
    if let Some(value) = key.strip_prefix("type:") {
        return Ok(CursorScope::Type(object_type_from_key(value)?));
    }
    if let Some(value) = key.strip_prefix("query:") {
        return Ok(CursorScope::Query(bifrost_types::QueryId(
            decode_key_string(value)?,
        )));
    }
    if let Some(value) = key.strip_prefix("folder:") {
        return Ok(CursorScope::Folder(bifrost_types::FolderId(
            decode_key_string(value)?,
        )));
    }
    if let Some(value) = key.strip_prefix("foldertype:") {
        let (folder, rest) = decode_key_string_with_rest(value)?;
        let ty = rest.strip_prefix(':').ok_or_else(|| {
            Error::CheckpointStore("foldertype scope key missing object type".to_string())
        })?;
        return Ok(CursorScope::FolderType {
            folder: bifrost_types::FolderId(folder),
            ty: object_type_from_key(ty)?,
        });
    }
    Err(Error::CheckpointStore(format!(
        "unknown cursor scope tag: {key}"
    )))
}

fn encode_key_string(value: &str) -> String {
    format!("{}:{value}", value.len())
}

#[allow(dead_code)]
fn decode_key_string(value: &str) -> Result<String, Error> {
    let (decoded, rest) = decode_key_string_with_rest(value)?;
    if rest.is_empty() {
        Ok(decoded)
    } else {
        Err(Error::CheckpointStore(format!(
            "scope key has trailing data: {rest}"
        )))
    }
}

#[allow(dead_code)]
fn decode_key_string_with_rest(value: &str) -> Result<(String, &str), Error> {
    let Some((len, tail)) = value.split_once(':') else {
        return Err(Error::CheckpointStore(
            "scope key string missing length delimiter".to_string(),
        ));
    };
    let len: usize = len.parse().map_err(|error| {
        Error::CheckpointStore(format!("scope key string has invalid length: {error}"))
    })?;
    if tail.len() < len {
        return Err(Error::CheckpointStore(
            "scope key string shorter than declared length".to_string(),
        ));
    }
    if !tail.is_char_boundary(len) {
        return Err(Error::CheckpointStore(
            "scope key string length splits a character".to_string(),
        ));
    }
    Ok((tail[..len].to_string(), &tail[len..]))
}

fn object_type_to_key(ty: ObjectType) -> Result<&'static str, Error> {
    match ty {
        ObjectType::Email => Ok("email"),
        ObjectType::Mailbox => Ok("mailbox"),
        ObjectType::Thread => Ok("thread"),
        ObjectType::Contact => Ok("contact"),
        ObjectType::EmailSubmission => Ok("email-submission"),
        ObjectType::CalendarEvent => Ok("calendar-event"),
        ObjectType::ContactGroup => Ok("contact-group"),
        _ => Err(Error::CheckpointStore(
            "unknown object type variant".to_string(),
        )),
    }
}

#[allow(dead_code)]
fn object_type_from_key(key: &str) -> Result<ObjectType, Error> {
    match key {
        "email" => Ok(ObjectType::Email),
        "mailbox" => Ok(ObjectType::Mailbox),
        "thread" => Ok(ObjectType::Thread),
        "contact" => Ok(ObjectType::Contact),
        "email-submission" => Ok(ObjectType::EmailSubmission),
        // `event` is the key of the former `ObjectType::CalendarEvent`, which bifrost
        // folded into `CalendarEvent`; rows written under it still decode.
        "calendar-event" | "event" => Ok(ObjectType::CalendarEvent),
        "contact-group" => Ok(ObjectType::ContactGroup),
        _ => Err(Error::CheckpointStore(format!(
            "unknown object type tag: {key}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::sync::Arc;

    use bifrost_sync::InMemoryCheckpointStore;
    use bifrost_types::{
        BackfillProgress, FolderId, OpaqueChangeState, OpaqueProgressBytes, Partition,
        PayloadVersion, ProtocolKind, QueryId, TraitEnvelopeVersion,
    };
    use db::db::{open_reader_pool, open_writer_pool};

    use super::*;

    #[test]
    fn scope_key_roundtrips() {
        let scopes = all_constructed_scopes();
        let mut keys = HashSet::new();
        for scope in &scopes {
            let key = scope_to_key(scope).expect("scope to key");
            let decoded = scope_from_key(&key).expect("scope from key");
            assert_eq!(decoded, *scope);
            assert!(keys.insert(key), "scope key collision for {scope:?}");
        }

        let err = scope_from_key("future:shape").expect_err("unknown tag should fail");
        assert!(matches!(err, Error::CheckpointStore(_)));
    }

    #[tokio::test]
    async fn checkpoint_store_change_roundtrip() {
        let (writer, reader, dir) = test_dbs("change");
        seed_account(&writer, "acct-a").await;
        let store = SqliteCheckpointStore::new(writer.clone(), reader);
        let account = AccountId("acct-a".to_string());
        let scope = CursorScope::Type(ObjectType::Email);

        assert_eq!(
            store
                .get_change_cursor(&account, &scope)
                .await
                .expect("empty get"),
            None
        );

        let first = change_cursor(scope.clone(), ProtocolKind::Jmap, 7, Some(vec![1, 2, 3]));
        store
            .put_change_cursor(&account, first.clone())
            .await
            .expect("put first");
        assert_eq!(
            store
                .get_change_cursor(&account, &scope)
                .await
                .expect("get first"),
            Some(first.clone())
        );

        let replacement = change_cursor(scope.clone(), ProtocolKind::Graph, 11, None);
        store
            .put_change_cursor(&account, replacement.clone())
            .await
            .expect("put replacement");
        assert_eq!(
            store
                .get_change_cursor(&account, &scope)
                .await
                .expect("get replacement"),
            Some(replacement.clone())
        );
        assert_eq!(count_rows(&writer, "change", "acct-a").await, 1);

        store
            .delete_change_cursor(&account, &scope)
            .await
            .expect("delete cursor");
        assert_eq!(
            store
                .get_change_cursor(&account, &scope)
                .await
                .expect("get after delete"),
            None
        );

        let missing_account = AccountId("missing".to_string());
        let err = store
            .put_change_cursor(&missing_account, replacement)
            .await
            .expect_err("missing account should fail FK");
        assert!(matches!(err, Error::CheckpointStore(_)));

        remove_test_dir(dir);
    }

    #[tokio::test]
    async fn checkpoint_store_backfill_roundtrip() {
        let (writer, reader, dir) = test_dbs("backfill");
        seed_account(&writer, "acct-a").await;
        let store = SqliteCheckpointStore::new(writer.clone(), reader);
        let account = AccountId("acct-a".to_string());
        let scope = CursorScope::Folder(FolderId("folder-a".to_string()));

        assert!(
            store
                .get_backfill(&account, &scope)
                .await
                .expect("empty get")
                .is_none()
        );

        let first = backfill_checkpoint(scope.clone(), b"A".to_vec(), 10, Some(vec![9]));
        store
            .put_backfill(&account, first.clone())
            .await
            .expect("put first");
        assert_backfill_eq(
            &store
                .get_backfill(&account, &scope)
                .await
                .expect("get first")
                .expect("first checkpoint"),
            &first,
        );

        let replacement = backfill_checkpoint(scope.clone(), b"A".to_vec(), 12, None);
        store
            .put_backfill(&account, replacement.clone())
            .await
            .expect("replace same partition");
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 1);
        assert_backfill_eq(
            &store
                .get_backfill(&account, &scope)
                .await
                .expect("get replacement")
                .expect("replacement checkpoint"),
            &replacement,
        );

        let later_insert_lower_progress =
            backfill_checkpoint(scope.clone(), b"B".to_vec(), 3, Some(vec![1, 2]));
        store
            .put_backfill(&account, later_insert_lower_progress)
            .await
            .expect("put second partition");
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 2);
        assert_backfill_eq(
            &store
                .get_backfill(&account, &scope)
                .await
                .expect("get latest")
                .expect("latest checkpoint"),
            &replacement,
        );

        let complete_lower_progress = backfill_checkpoint(
            scope.clone(),
            BACKFILL_COMPLETION_PARTITION.to_vec(),
            1,
            None,
        );
        store
            .put_backfill(&account, complete_lower_progress.clone())
            .await
            .expect("put completion marker");
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 3);
        assert_backfill_eq(
            &store
                .get_backfill(&account, &scope)
                .await
                .expect("get completion marker")
                .expect("completion checkpoint"),
            &complete_lower_progress,
        );

        remove_test_dir(dir);
    }

    /// Mirrors bifrost's `delete_backfill_drops_every_partition_for_the_scope_only`.
    /// Both halves matter: every partition for the target scope goes (including
    /// the completion marker, which is what would otherwise skip the id-re-minting
    /// inventory walk), and no other scope on the same account is touched.
    #[tokio::test]
    async fn delete_backfill_drops_every_partition_for_the_scope_only() {
        let (writer, reader, dir) = test_dbs("delete-backfill");
        seed_account(&writer, "acct-a").await;
        let store = SqliteCheckpointStore::new(writer.clone(), reader);
        let account = AccountId("acct-a".to_string());
        let target = CursorScope::Folder(FolderId("folder-a".to_string()));
        let bystander = CursorScope::Folder(FolderId("folder-b".to_string()));

        for partition in [
            b"A".to_vec(),
            b"B".to_vec(),
            BACKFILL_COMPLETION_PARTITION.to_vec(),
        ] {
            store
                .put_backfill(
                    &account,
                    backfill_checkpoint(target.clone(), partition, 5, None),
                )
                .await
                .expect("put target partition");
        }
        let survivor = backfill_checkpoint(bystander.clone(), b"A".to_vec(), 7, None);
        store
            .put_backfill(&account, survivor.clone())
            .await
            .expect("put bystander partition");
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 4);

        store
            .delete_backfill(&account, &target)
            .await
            .expect("delete backfill");

        assert!(
            store
                .get_backfill(&account, &target)
                .await
                .expect("get target after delete")
                .is_none(),
            "completion marker and every partition for the scope must be gone"
        );
        assert_backfill_eq(
            &store
                .get_backfill(&account, &bystander)
                .await
                .expect("get bystander after delete")
                .expect("bystander scope must survive"),
            &survivor,
        );
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 1);

        remove_test_dir(dir);
    }

    /// The account-wide reset drops every change cursor and backfill row of the
    /// account across scopes, completion marker included, writes the ledger it
    /// was handed, and leaves every other account's rows alone.
    #[tokio::test]
    async fn clear_account_checkpoints_drops_every_row_of_the_account_only() {
        let (writer, reader, dir) = test_dbs("clear-account");
        seed_account(&writer, "acct-a").await;
        seed_account(&writer, "acct-b").await;
        let store = SqliteCheckpointStore::new(writer.clone(), reader);
        let target = AccountId("acct-a".to_string());
        let bystander = AccountId("acct-b".to_string());
        let email = CursorScope::Type(ObjectType::Email);
        let folder = CursorScope::Folder(FolderId("folder-a".to_string()));

        for account in [&target, &bystander] {
            store
                .put_change_cursor(
                    account,
                    change_cursor(email.clone(), ProtocolKind::Jmap, 1, None),
                )
                .await
                .expect("put change cursor");
            for partition in [b"A".to_vec(), BACKFILL_COMPLETION_PARTITION.to_vec()] {
                store
                    .put_backfill(
                        account,
                        backfill_checkpoint(folder.clone(), partition, 5, None),
                    )
                    .await
                    .expect("put backfill partition");
            }
        }

        let ledger = DebtLedger::new();
        let expected_ledger = encode_ledger(&ledger);
        store
            .clear_account_checkpoints(&target, ledger)
            .await
            .expect("clear account checkpoints");

        assert_eq!(count_rows(&writer, "change", "acct-a").await, 0);
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 0);
        assert_eq!(count_rows(&writer, "change", "acct-b").await, 1);
        assert_eq!(count_rows(&writer, "backfill", "acct-b").await, 2);
        assert!(
            store
                .get_backfill(&target, &folder)
                .await
                .expect("get cleared backfill")
                .is_none()
        );
        assert!(
            store
                .get_change_cursor(&bystander, &email)
                .await
                .expect("get bystander cursor")
                .is_some()
        );
        assert_eq!(
            encode_ledger(&store.get_ledger(&target).await.expect("get ledger")),
            expected_ledger
        );

        remove_test_dir(dir);
    }

    /// The ledger half of `apply_transition` survives a process restart: a
    /// FRESH store over the same database returns a ledger that still blocks
    /// completion for the degraded scope and re-encodes byte-identically
    /// (bifrost's `encode_ledger` is deterministic, pinned on its side).
    /// This is the exact degradation the old in-memory ledger map had -
    /// a restart forgot accepted debt and a degraded scope came back clean.
    #[tokio::test]
    async fn ledger_survives_a_store_restart() {
        use bifrost_types::{
            AccountErrorBuilder, CoverageDomain, DiagnosticText, InventoryCoverageReport,
            InventoryObligation, ObjectId, ObligationKey, PrimaryCause, RequestCause,
        };

        let (writer, reader, dir) = test_dbs("ledger_restart");
        seed_account(&writer, "acct-a").await;
        let account = AccountId("acct-a".to_string());
        let scope = CursorScope::Type(ObjectType::Email);

        let error = AccountErrorBuilder::new(PrimaryCause::Request(RequestCause::Malformed {
            detail: DiagnosticText::support_only("unrepresentable"),
        }))
        .try_build()
        .expect("valid account error classification");
        let mut ledger = DebtLedger::new();
        ledger.ingest_debt_only(
            &InventoryCoverageReport::degraded(
                CoverageDomain::full(scope.clone()),
                vec![InventoryObligation::Object {
                    key: ObligationKey(b"ob-1".to_vec()),
                    id: ObjectId("m-1".to_string()),
                    error,
                    repair: Vec::new(),
                }],
            ),
            // Proof orders are minted only by the coverage owner.
            bifrost_sync::cursor::PendingCoverage::new().next_generation(),
            0,
        );
        assert!(!ledger.is_empty(), "the staged ledger must carry debt");
        assert!(!ledger.completion_permitted(&scope));
        let expected = bifrost_sync::encode_ledger(&ledger);

        let store = SqliteCheckpointStore::new(writer.clone(), reader.clone());
        store
            .apply_transition(
                &account,
                bifrost_sync::CheckpointTransition {
                    checkpoint: Checkpoint::Change(change_cursor(
                        scope.clone(),
                        ProtocolKind::Jmap,
                        1,
                        None,
                    )),
                    ledger,
                },
            )
            .await
            .expect("apply transition");
        drop(store);

        let reopened = SqliteCheckpointStore::new(writer, reader);
        let restored = reopened.get_ledger(&account).await.expect("restored get");
        assert!(
            !restored.is_empty(),
            "restart must not forget accepted debt"
        );
        assert!(
            !restored.completion_permitted(&scope),
            "restored debt must still block completion for the degraded scope"
        );
        assert_eq!(bifrost_sync::encode_ledger(&restored), expected);

        // The checkpoint half of the same transition is durable too.
        assert!(
            reopened
                .get_change_cursor(&account, &scope)
                .await
                .expect("restored cursor get")
                .is_some()
        );

        // An account with no ledger row is a fresh default, not an error.
        let fresh = reopened
            .get_ledger(&AccountId("acct-b".to_string()))
            .await
            .expect("absent ledger get");
        assert!(fresh.is_empty());

        remove_test_dir(dir);
    }

    #[tokio::test]
    async fn checkpoint_store_matches_in_memory() {
        let (writer, reader, dir) = test_dbs("parity");
        seed_account(&writer, "acct-a").await;
        seed_account(&writer, "acct-b").await;
        let sqlite =
            Arc::new(SqliteCheckpointStore::new(writer, reader)) as Arc<dyn CheckpointStore>;
        let memory = Arc::new(InMemoryCheckpointStore::new()) as Arc<dyn CheckpointStore>;

        run_checkpoint_script(Arc::clone(&sqlite)).await;
        run_checkpoint_script(Arc::clone(&memory)).await;

        let accounts = [
            AccountId("acct-a".to_string()),
            AccountId("acct-b".to_string()),
        ];
        let scopes = [
            CursorScope::Account,
            CursorScope::Type(ObjectType::Email),
            CursorScope::Folder(FolderId("folder-a".to_string())),
        ];
        for account in &accounts {
            for scope in &scopes {
                assert_eq!(
                    sqlite
                        .get_change_cursor(account, scope)
                        .await
                        .expect("sqlite change get"),
                    memory
                        .get_change_cursor(account, scope)
                        .await
                        .expect("memory change get"),
                );
                assert_backfill_options_eq(
                    sqlite
                        .get_backfill(account, scope)
                        .await
                        .expect("sqlite backfill get"),
                    memory
                        .get_backfill(account, scope)
                        .await
                        .expect("memory backfill get"),
                );
            }
        }

        remove_test_dir(dir);
    }

    async fn run_checkpoint_script(store: Arc<dyn CheckpointStore>) {
        let acct_a = AccountId("acct-a".to_string());
        let acct_b = AccountId("acct-b".to_string());
        let account_scope = CursorScope::Account;
        let email_scope = CursorScope::Type(ObjectType::Email);
        let folder_scope = CursorScope::Folder(FolderId("folder-a".to_string()));

        store
            .put_change_cursor(
                &acct_a,
                change_cursor(account_scope.clone(), ProtocolKind::Gmail, 1, None),
            )
            .await
            .expect("put acct a account change");
        store
            .put_change_cursor(
                &acct_b,
                change_cursor(account_scope.clone(), ProtocolKind::Gmail, 2, Some(vec![8])),
            )
            .await
            .expect("put acct b account change");
        store
            .put_change_cursor(
                &acct_a,
                change_cursor(email_scope.clone(), ProtocolKind::Jmap, 3, Some(vec![1])),
            )
            .await
            .expect("put acct a email change");
        store
            .put_change_cursor(
                &acct_a,
                change_cursor(email_scope.clone(), ProtocolKind::Jmap, 4, None),
            )
            .await
            .expect("replace acct a email change");
        store
            .delete_change_cursor(&acct_a, &email_scope)
            .await
            .expect("delete acct a email change");

        store
            .put_backfill(
                &acct_a,
                backfill_checkpoint(folder_scope.clone(), b"A".to_vec(), 10, None),
            )
            .await
            .expect("put partition A");
        store
            .put_backfill(
                &acct_a,
                backfill_checkpoint(folder_scope.clone(), b"B".to_vec(), 3, Some(vec![3])),
            )
            .await
            .expect("put partition B");
        store
            .put_backfill(
                &acct_b,
                backfill_checkpoint(folder_scope, b"A".to_vec(), 20, Some(vec![2])),
            )
            .await
            .expect("put acct b partition");
    }

    fn all_constructed_scopes() -> Vec<CursorScope> {
        let mut scopes = vec![CursorScope::Account];
        for ty in all_object_types() {
            scopes.push(CursorScope::Type(ty));
        }
        scopes.push(CursorScope::Query(QueryId(
            "query:has\x1fdelims".to_string(),
        )));
        scopes.push(CursorScope::Folder(FolderId(
            "folder:has\x1fdelims".to_string(),
        )));
        scopes.push(CursorScope::FolderType {
            folder: FolderId("folder:type:\x1fcompound".to_string()),
            ty: ObjectType::CalendarEvent,
        });
        scopes
    }

    fn all_object_types() -> Vec<ObjectType> {
        vec![
            ObjectType::Email,
            ObjectType::Mailbox,
            ObjectType::Thread,
            ObjectType::Contact,
            ObjectType::EmailSubmission,
            ObjectType::CalendarEvent,
            ObjectType::ContactGroup,
        ]
    }

    fn change_cursor(
        scope: CursorScope,
        protocol: ProtocolKind,
        marker: u8,
        advanced: Option<Vec<u8>>,
    ) -> ChangeCursor {
        ChangeCursor {
            scope,
            server_state: OpaqueChangeState {
                protocol,
                envelope_version: PayloadVersion::new(u32::from(marker) + 100),
                bytes: vec![marker, marker.saturating_add(1)],
            },
            advanced_through: advanced.map(OpaqueProgressBytes),
            envelope_version: TraitEnvelopeVersion::new(1),
        }
    }

    fn backfill_checkpoint(
        scope: CursorScope,
        partition: Vec<u8>,
        items_done: u64,
        marker: Option<Vec<u8>>,
    ) -> BackfillCheckpoint {
        BackfillCheckpoint {
            scope,
            partition: Partition(partition),
            progress_marker: marker.map(OpaqueProgressBytes),
            progress: BackfillProgress {
                items_done,
                items_estimated: Some(items_done.saturating_add(100)),
            },
            envelope_version: TraitEnvelopeVersion::new(1),
        }
    }

    fn assert_backfill_options_eq(
        left: Option<BackfillCheckpoint>,
        right: Option<BackfillCheckpoint>,
    ) {
        match (left, right) {
            (None, None) => {}
            (Some(left), Some(right)) => assert_backfill_eq(&left, &right),
            (left, right) => panic!("backfill mismatch: {left:?} != {right:?}"),
        }
    }

    fn assert_backfill_eq(left: &BackfillCheckpoint, right: &BackfillCheckpoint) {
        assert_eq!(left.scope, right.scope);
        assert_eq!(left.partition, right.partition);
        assert_eq!(left.progress_marker, right.progress_marker);
        assert_eq!(left.progress.items_done, right.progress.items_done);
        assert_eq!(
            left.progress.items_estimated,
            right.progress.items_estimated
        );
        assert_eq!(left.envelope_version, right.envelope_version);
    }

    fn test_dbs(name: &str) -> (WriterPool, ReadDbState, std::path::PathBuf) {
        let dir = std::env::current_dir()
            .expect("current dir")
            .join("target")
            .join("bifrost-checkpoint-store-tests")
            .join(format!("{name}-{}", uuid::Uuid::new_v4()));
        let writer = open_writer_pool(&dir).expect("open writer pool");
        let reader = open_reader_pool(&dir).expect("open reader pool");
        (writer, reader, dir)
    }

    async fn seed_account(writer: &WriterPool, id: &str) {
        writer
            .with_write({
                let id = id.to_string();
                move |conn| {
                    conn.execute(
                        "INSERT INTO accounts (
                            id, email, provider, auth_method, account_name, account_color
                         ) VALUES (?1, ?2, 'jmap', 'oauth2', 'Test', '#000000')",
                        params![id, format!("{id}@example.test")],
                    )
                    .map_err(|error| error.to_string())?;
                    Ok(())
                }
            })
            .await
            .expect("seed account");
    }

    async fn count_rows(writer: &WriterPool, kind: &str, account_id: &str) -> i64 {
        let kind = kind.to_string();
        let account_id = account_id.to_string();
        writer
            .with_read(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sync_cursors
                     WHERE kind = ?1 AND account_id = ?2",
                    params![kind, account_id],
                    |row| row.get(0),
                )
                .map_err(|error| error.to_string())
            })
            .await
            .expect("count rows")
    }

    fn remove_test_dir(dir: std::path::PathBuf) {
        let _ = std::fs::remove_dir_all(dir);
    }
}
