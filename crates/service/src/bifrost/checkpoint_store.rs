use std::future::Future;
use std::pin::Pin;

use bifrost_sync::cursor::{
    AttachmentFence, ChangeLaneRead, ChangeRowIdentity, ChangeRowMetadata, LaneGeneration,
    LaneRead, LineageBegin, LineageId, PurgeLane, RetireExpect, RetirementOp, RowTag,
    ScopeGenerations, ScopeLineage,
    store::{backfill_checkpoint_compacts, backfill_checkpoint_is_later},
};
use bifrost_sync::{
    CheckpointStore, CheckpointTransition, DebtLedger, Error, decode_envelope, decode_ledger,
    encode_envelope, encode_ledger,
};
use bifrost_types::IdentityGeneration;
use bifrost_types::{
    AccountId, BackfillCheckpoint, ChangeCursor, Checkpoint, CursorScope, ObjectType,
};
use db::db::{OptionalExtension, ReadDbState, WriteTxn, WriterPool, params};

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
    fn claim_attachment<'a>(
        &'a self,
        account: &'a AccountId,
    ) -> Pin<Box<dyn Future<Output = Result<AttachmentFence, Error>> + Send + 'a>> {
        self.transact(account, |tx, account| {
            let (epoch, reset) = account_authority(tx, account)?;
            let epoch = next(epoch)?;
            tx.execute(
                "INSERT INTO sync_account_authority VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id) DO UPDATE SET epoch = excluded.epoch",
                params![account, epoch.to_be_bytes(), reset.to_be_bytes()],
            )
            .map_err(store_error)?;
            Ok(AttachmentFence::new(epoch))
        })
    }

    fn clear_account_checkpoints<'a>(
        &'a self,
        account: &'a AccountId,
        fence: AttachmentFence,
        ledger: DebtLedger,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        self.mutate(account, fence, move |tx, account, reset| {
            tx.execute(
                "INSERT INTO sync_account_authority VALUES (?1, ?2, ?3)
                 ON CONFLICT(account_id) DO UPDATE SET reset_generation = excluded.reset_generation",
                params![account, fence.epoch().to_be_bytes(), next(reset)?.to_be_bytes()],
            ).map_err(store_error)?;
            tx.execute("DELETE FROM sync_cursors WHERE account_id = ?1", [account]).map_err(store_error)?;
            tx.execute("DELETE FROM sync_scope_lineages WHERE account_id = ?1", [account]).map_err(store_error)?;
            tx.execute(
                "UPDATE sync_lane_authority SET generation = zeroblob(8) WHERE account_id = ?1",
                [account],
            ).map_err(store_error)?;
            write_ledger(tx, account, &ledger)
        })
    }

    fn put_ledger<'a>(
        &'a self,
        account: &'a AccountId,
        fence: AttachmentFence,
        ledger: DebtLedger,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        self.mutate(account, fence, move |tx, account, _| {
            write_ledger(tx, account, &ledger)
        })
    }

    fn apply_transition<'a>(
        &'a self,
        account: &'a AccountId,
        fence: AttachmentFence,
        transition: CheckpointTransition,
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        self.mutate(account, fence, move |tx, account, reset| {
            let CheckpointTransition {
                checkpoint,
                ledger,
                expected_generation,
                row_tag,
            } = transition;
            let (scope, kind, partition, count, tag) = match &checkpoint {
                Checkpoint::Change(cursor) => {
                    (&cursor.scope, "change", &[][..], 0, row_tag.map(tag_bytes))
                }
                Checkpoint::Backfill(row) => (
                    &row.scope,
                    "backfill",
                    row.partition.0.as_slice(),
                    i64::try_from(row.progress.items_done).map_err(store_error)?,
                    None,
                ),
                _ => return Err(store_error("unknown checkpoint variant")),
            };
            let scope = scope_to_key(scope)?;
            compare(
                expected_generation,
                generation(tx, account, &scope, kind, reset)?,
            )?;
            if let Checkpoint::Backfill(candidate) = &checkpoint
                && backfill_checkpoint_compacts(candidate, candidate)
            {
                for (partition, stored) in backfill_rows(tx, account, &scope)? {
                    if backfill_checkpoint_compacts(candidate, &stored) {
                        tx.execute(
                            "DELETE FROM sync_cursors WHERE account_id = ?1 AND scope_key = ?2
                             AND kind = 'backfill' AND partition_key = ?3",
                            params![account, scope, partition],
                        )
                        .map_err(store_error)?;
                    }
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO sync_cursors
                 (account_id, kind, scope_key, partition_key, items_done, checkpoint_blob, row_tag)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    account,
                    kind,
                    scope,
                    partition,
                    count,
                    encode_envelope(&checkpoint),
                    tag
                ],
            )
            .map_err(store_error)?;
            write_ledger(tx, account, &ledger)
        })
    }

    fn invalidate_scope<'a>(
        &'a self,
        account: &'a AccountId,
        fence: AttachmentFence,
        op: RetirementOp,
        scopes: &'a [CursorScope],
        lanes: &'a [PurgeLane],
    ) -> Pin<Box<dyn Future<Output = Result<(), Error>> + Send + 'a>> {
        let scopes = scopes
            .iter()
            .map(scope_to_key)
            .collect::<Result<Vec<_>, _>>();
        let lanes = lanes.to_vec();
        self.mutate(account, fence, move |tx, account, reset| {
            let op = identity_bytes(op.epoch(), op.sequence());
            for scope in scopes? {
                for &lane in &lanes {
                    let kind = lane_key(lane)?;
                    let applied: Option<[u8; 16]> = tx
                        .query_row(
                            "SELECT retirement_op FROM sync_lane_authority
                         WHERE account_id = ?1 AND scope_key = ?2 AND kind = ?3",
                            params![account, scope, kind],
                            |row| row.get(0),
                        )
                        .optional()
                        .map_err(store_error)?
                        .flatten();
                    if applied.is_none_or(|prior| prior < op) {
                        advance_lane(tx, account, &scope, kind, reset, true)?;
                        tx.execute(
                            "UPDATE sync_lane_authority SET retirement_op = ?4
                             WHERE account_id = ?1 AND scope_key = ?2 AND kind = ?3",
                            params![account, scope, kind, op],
                        )
                        .map_err(store_error)?;
                    }
                }
            }
            Ok(())
        })
    }

    fn read_change_lane<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<ChangeLaneRead, Error>> + Send + 'a>> {
        let scope = scope_to_key(scope);
        self.transact(account, move |tx, account| {
            let scope = scope?;
            let (_, reset) = account_authority(tx, account)?;
            let metadata = change_metadata(tx, account, &scope, reset)?;
            Ok(ChangeLaneRead {
                generation: metadata.generation,
                backfill_generation: generation(tx, account, &scope, "backfill", reset)?,
                checkpoint: change_cursor(tx, account, &scope)?,
                row_tag: metadata.tag,
            })
        })
    }

    fn get_change_cursor<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ChangeCursor>, Error>> + Send + 'a>> {
        Box::pin(async move { Ok(self.read_change_lane(account, scope).await?.checkpoint) })
    }

    fn read_backfill_lane<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<LaneRead<BackfillCheckpoint>, Error>> + Send + 'a>>
    {
        let scope = scope_to_key(scope);
        self.transact(account, move |tx, account| {
            let scope = scope?;
            let (_, reset) = account_authority(tx, account)?;
            let mut checkpoint = None;
            for (_, candidate) in backfill_rows(tx, account, &scope)? {
                if checkpoint
                    .as_ref()
                    .is_none_or(|stored| backfill_checkpoint_is_later(&candidate, stored))
                {
                    checkpoint = Some(candidate);
                }
            }
            Ok(LaneRead {
                generation: generation(tx, account, &scope, "backfill", reset)?,
                checkpoint,
            })
        })
    }

    fn read_change_metadata<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<ChangeRowMetadata, Error>> + Send + 'a>> {
        let scope = scope_to_key(scope);
        self.transact(account, move |tx, account| {
            let (_, reset) = account_authority(tx, account)?;
            change_metadata(tx, account, &scope?, reset)
        })
    }

    fn retire_lane<'a>(
        &'a self,
        account: &'a AccountId,
        fence: AttachmentFence,
        scope: &'a CursorScope,
        lane: PurgeLane,
        expect: RetireExpect,
    ) -> Pin<Box<dyn Future<Output = Result<bool, Error>> + Send + 'a>> {
        let scope = scope_to_key(scope);
        self.mutate(account, fence, move |tx, account, reset| {
            let scope = scope?;
            let kind = lane_key(lane)?;
            let matches = match expect {
                RetireExpect::Current => true,
                RetireExpect::Generation(expected) => {
                    generation(tx, account, &scope, kind, reset)? == expected
                }
                RetireExpect::Row(tag) => {
                    lane == PurgeLane::Change
                        && change_metadata(tx, account, &scope, reset)?.tag == Some(tag)
                }
                _ => return Err(store_error("unknown retirement expectation")),
            };
            if matches {
                advance_lane(tx, account, &scope, kind, reset, true)?;
            }
            Ok(matches)
        })
    }

    fn get_scope_lineage<'a>(
        &'a self,
        account: &'a AccountId,
        scope: &'a CursorScope,
    ) -> Pin<Box<dyn Future<Output = Result<Option<ScopeLineage>, Error>> + Send + 'a>> {
        let scope = scope_to_key(scope);
        self.transact(account, move |tx, account| {
            tx.query_row(
                "SELECT lineage_id, identity_generation FROM sync_scope_lineages
                 WHERE account_id = ?1 AND scope_key = ?2",
                params![account, scope?],
                |row| {
                    Ok(ScopeLineage {
                        id: LineageId(row.get(0)?),
                        generation: IdentityGeneration(row.get(1)?),
                    })
                },
            )
            .optional()
            .map_err(store_error)
        })
    }

    fn begin_scope_lineage<'a>(
        &'a self,
        account: &'a AccountId,
        fence: AttachmentFence,
        begin: LineageBegin,
        ledger: DebtLedger,
    ) -> Pin<Box<dyn Future<Output = Result<ScopeGenerations, Error>> + Send + 'a>> {
        self.mutate(account, fence, move |tx, account, reset| {
            let scope = scope_to_key(&begin.scope)?;
            if let Some(expected) = begin.expected_generations {
                compare(
                    Some(expected.change),
                    generation(tx, account, &scope, "change", reset)?,
                )?;
                compare(
                    Some(expected.backfill),
                    generation(tx, account, &scope, "backfill", reset)?,
                )?;
            }
            if !begin.delete_change_cursor
                && let Some(expected) = begin.expected_change_row
            {
                let metadata = change_metadata(tx, account, &scope, reset)?;
                let matches = match expected {
                    ChangeRowIdentity::Absent => !metadata.present,
                    ChangeRowIdentity::Tagged(tag) => metadata.tag == Some(tag),
                    ChangeRowIdentity::Legacy(cursor) => {
                        metadata.tag.is_none()
                            && change_cursor(tx, account, &scope)? == Some(cursor)
                    }
                    _ => false,
                };
                if !matches {
                    return Err(Error::Superseded);
                }
            }
            let change = advance_lane(
                tx,
                account,
                &scope,
                "change",
                reset,
                begin.delete_change_cursor,
            )?;
            let backfill = advance_lane(tx, account, &scope, "backfill", reset, true)?;
            tx.execute(
                "INSERT OR REPLACE INTO sync_scope_lineages VALUES (?1, ?2, ?3, ?4)",
                params![
                    account,
                    scope,
                    begin.lineage.id.0,
                    begin.lineage.generation.0
                ],
            )
            .map_err(store_error)?;
            write_ledger(tx, account, &ledger)?;
            Ok(ScopeGenerations { change, backfill })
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
}

impl SqliteCheckpointStore {
    fn transact<T: Send + 'static>(
        &self,
        account: &AccountId,
        work: impl FnOnce(&WriteTxn<'_>, &str) -> Result<T, Error> + Send + 'static,
    ) -> Pin<Box<dyn Future<Output = Result<T, Error>> + Send + '_>> {
        let account = account.0.clone();
        Box::pin(self.writer.with_write_mapped(
            move |conn| {
                let tx = conn.transaction().map_err(store_error)?;
                let value = work(&tx, &account)?;
                tx.commit().map_err(store_error)?;
                Ok(value)
            },
            Error::CheckpointStore,
        ))
    }

    fn mutate<T: Send + 'static>(
        &self,
        account: &AccountId,
        fence: AttachmentFence,
        work: impl FnOnce(&WriteTxn<'_>, &str, u64) -> Result<T, Error> + Send + 'static,
    ) -> Pin<Box<dyn Future<Output = Result<T, Error>> + Send + '_>> {
        self.transact(account, move |tx, account| {
            let (epoch, reset) = account_authority(tx, account)?;
            if epoch != fence.epoch() {
                return Err(Error::AttachmentFenced(AccountId(account.to_owned())));
            }
            work(tx, account, reset)
        })
    }
}

fn store_error(error: impl std::fmt::Display) -> Error {
    Error::CheckpointStore(error.to_string())
}

fn next(value: u64) -> Result<u64, Error> {
    value
        .checked_add(1)
        .ok_or_else(|| store_error("checkpoint authority counter exhausted"))
}

fn account_authority(tx: &WriteTxn<'_>, account: &str) -> Result<(u64, u64), Error> {
    tx.query_row(
        "SELECT epoch, reset_generation FROM sync_account_authority WHERE account_id = ?1",
        [account],
        |row| {
            Ok((
                u64::from_be_bytes(row.get(0)?),
                u64::from_be_bytes(row.get(1)?),
            ))
        },
    )
    .optional()
    .map(Option::unwrap_or_default)
    .map_err(store_error)
}

fn lane_key(lane: PurgeLane) -> Result<&'static str, Error> {
    match lane {
        PurgeLane::Change => Ok("change"),
        PurgeLane::Backfill => Ok("backfill"),
        _ => Err(store_error("unknown purge lane")),
    }
}

fn generation(
    tx: &WriteTxn<'_>,
    account: &str,
    scope: &str,
    kind: &str,
    reset: u64,
) -> Result<LaneGeneration, Error> {
    let lane = tx
        .query_row(
            "SELECT generation FROM sync_lane_authority
         WHERE account_id = ?1 AND scope_key = ?2 AND kind = ?3",
            params![account, scope, kind],
            |row| Ok(u64::from_be_bytes(row.get(0)?)),
        )
        .optional()
        .map_err(store_error)?
        .unwrap_or_default();
    Ok(LaneGeneration {
        account_reset: reset,
        lane,
    })
}

fn compare(expected: Option<LaneGeneration>, current: LaneGeneration) -> Result<(), Error> {
    if expected.is_some_and(|expected| expected != current) {
        return Err(Error::Superseded);
    }
    Ok(())
}

fn advance_lane(
    tx: &WriteTxn<'_>,
    account: &str,
    scope: &str,
    kind: &str,
    reset: u64,
    delete: bool,
) -> Result<LaneGeneration, Error> {
    let lane = next(generation(tx, account, scope, kind, reset)?.lane)?;
    tx.execute(
        "INSERT INTO sync_lane_authority (account_id, scope_key, kind, generation)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(account_id, scope_key, kind) DO UPDATE SET generation = excluded.generation",
        params![account, scope, kind, lane.to_be_bytes()],
    )
    .map_err(store_error)?;
    if delete {
        tx.execute(
            "DELETE FROM sync_cursors WHERE account_id = ?1 AND scope_key = ?2 AND kind = ?3",
            params![account, scope, kind],
        )
        .map_err(store_error)?;
    }
    Ok(LaneGeneration {
        account_reset: reset,
        lane,
    })
}

fn identity_bytes(epoch: u64, sequence: u64) -> [u8; 16] {
    ((u128::from(epoch) << 64) | u128::from(sequence)).to_be_bytes()
}

fn tag_bytes(tag: RowTag) -> [u8; 16] {
    identity_bytes(tag.epoch, tag.sequence)
}

fn change_metadata(
    tx: &WriteTxn<'_>,
    account: &str,
    scope: &str,
    reset: u64,
) -> Result<ChangeRowMetadata, Error> {
    let row: Option<Option<[u8; 16]>> = tx
        .query_row(
            "SELECT row_tag FROM sync_cursors
         WHERE account_id = ?1 AND scope_key = ?2 AND kind = 'change' AND partition_key = X''",
            params![account, scope],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    Ok(ChangeRowMetadata {
        generation: generation(tx, account, scope, "change", reset)?,
        present: row.is_some(),
        tag: row.flatten().map(|bytes| {
            let (epoch, sequence) = bytes.split_at(8);
            RowTag {
                epoch: u64::from_be_bytes(epoch.try_into().expect("eight epoch bytes")),
                sequence: u64::from_be_bytes(sequence.try_into().expect("eight tag bytes")),
            }
        }),
    })
}

fn change_cursor(
    tx: &WriteTxn<'_>,
    account: &str,
    scope: &str,
) -> Result<Option<ChangeCursor>, Error> {
    let blob: Option<Vec<u8>> = tx
        .query_row(
            "SELECT checkpoint_blob FROM sync_cursors
         WHERE account_id = ?1 AND scope_key = ?2 AND kind = 'change' AND partition_key = X''",
            params![account, scope],
            |row| row.get(0),
        )
        .optional()
        .map_err(store_error)?;
    blob.map(|blob| match decode_envelope(&blob)? {
        Checkpoint::Change(cursor) => Ok(cursor),
        _ => Err(store_error(
            "change row contains a different checkpoint kind",
        )),
    })
    .transpose()
}

fn backfill_rows(
    tx: &WriteTxn<'_>,
    account: &str,
    scope: &str,
) -> Result<Vec<(Vec<u8>, BackfillCheckpoint)>, Error> {
    let mut stmt = tx
        .prepare(
            "SELECT partition_key, checkpoint_blob FROM sync_cursors
         WHERE account_id = ?1 AND scope_key = ?2 AND kind = 'backfill'",
        )
        .map_err(store_error)?;
    let mut rows = stmt.query(params![account, scope]).map_err(store_error)?;
    let mut checkpoints = Vec::new();
    while let Some(row) = rows.next().map_err(store_error)? {
        let blob: Vec<u8> = row.get(1).map_err(store_error)?;
        match decode_envelope(&blob)? {
            Checkpoint::Backfill(checkpoint) => {
                checkpoints.push((row.get(0).map_err(store_error)?, checkpoint));
            }
            _ => {
                return Err(store_error(
                    "backfill row contains a different checkpoint kind",
                ));
            }
        }
    }
    Ok(checkpoints)
}

fn write_ledger(tx: &WriteTxn<'_>, account: &str, ledger: &DebtLedger) -> Result<(), Error> {
    tx.execute(
        "INSERT OR REPLACE INTO sync_ledgers (account_id, ledger_blob) VALUES (?1, ?2)",
        params![account, encode_ledger(ledger)],
    )
    .map_err(store_error)?;
    Ok(())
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
    async fn retirement_history_and_attachment_authority_survive_account_clear() {
        let (writer, reader, dir) = test_dbs("authority");
        let account = AccountId("acct-a".into());
        seed_account(&writer, &account.0).await;
        let scope = CursorScope::Type(ObjectType::Email);
        let store = SqliteCheckpointStore::new(writer, reader);
        let old_fence = store
            .claim_attachment(&account)
            .await
            .expect("checkpoint store operation");
        let op = RetirementOp::new(old_fence, 1);
        store
            .invalidate_scope(
                &account,
                old_fence,
                op,
                std::slice::from_ref(&scope),
                &[PurgeLane::Change],
            )
            .await
            .expect("checkpoint store operation");
        let old_generation = store
            .read_change_lane(&account, &scope)
            .await
            .expect("checkpoint store operation")
            .generation;
        store
            .clear_account_checkpoints(&account, old_fence, DebtLedger::default())
            .await
            .expect("checkpoint store operation");
        let fence = store
            .claim_attachment(&account)
            .await
            .expect("checkpoint store operation");
        let cursor = change_cursor(scope.clone(), ProtocolKind::Jmap, 1, None);
        assert!(matches!(
            store
                .put_change_cursor(&account, old_fence, cursor.clone())
                .await,
            Err(Error::AttachmentFenced(_))
        ));
        let mut transition = CheckpointTransition {
            checkpoint: Checkpoint::Change(cursor.clone()),
            expected_generation: Some(old_generation),
            row_tag: Some(RowTag {
                epoch: 1 << 63,
                sequence: u64::MAX,
            }),
            ledger: DebtLedger::default(),
        };
        assert!(matches!(
            store
                .apply_transition(&account, fence, transition.clone())
                .await,
            Err(Error::Superseded)
        ));
        transition.expected_generation = Some(
            store
                .read_change_lane(&account, &scope)
                .await
                .expect("checkpoint store operation")
                .generation,
        );
        store
            .apply_transition(&account, fence, transition.clone())
            .await
            .expect("checkpoint store operation");
        store
            .invalidate_scope(
                &account,
                fence,
                op,
                std::slice::from_ref(&scope),
                &[PurgeLane::Change],
            )
            .await
            .expect("checkpoint store operation");
        let retained = store
            .read_change_lane(&account, &scope)
            .await
            .expect("checkpoint store operation");
        assert_eq!(retained.checkpoint, Some(cursor));
        assert_eq!(retained.row_tag, transition.row_tag);
        assert_eq!(Some(retained.generation), transition.expected_generation);
        remove_test_dir(dir);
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
            .put_change_cursor(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                first.clone(),
            )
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
            .put_change_cursor(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                replacement.clone(),
            )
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
            .retire_lane(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                &scope,
                PurgeLane::Change,
                RetireExpect::Current,
            )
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
            .put_change_cursor(&missing_account, AttachmentFence::new(0), replacement)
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
            .put_backfill(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                first.clone(),
            )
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
            .put_backfill(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                replacement.clone(),
            )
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
            .put_backfill(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                later_insert_lower_progress,
            )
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
            2,
            None,
        );
        store
            .put_backfill(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                complete_lower_progress.clone(),
            )
            .await
            .expect("put completion marker");
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 1);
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
                    store
                        .claim_attachment(&account)
                        .await
                        .expect("claim attachment"),
                    backfill_checkpoint(target.clone(), partition, 5, None),
                )
                .await
                .expect("put target partition");
        }
        let survivor = backfill_checkpoint(bystander.clone(), b"A".to_vec(), 7, None);
        store
            .put_backfill(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                survivor.clone(),
            )
            .await
            .expect("put bystander partition");
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 2);

        store
            .retire_lane(
                &account,
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                &target,
                PurgeLane::Backfill,
                RetireExpect::Current,
            )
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
                    store
                        .claim_attachment(account)
                        .await
                        .expect("claim attachment"),
                    change_cursor(email.clone(), ProtocolKind::Jmap, 1, None),
                )
                .await
                .expect("put change cursor");
            for partition in [b"A".to_vec(), BACKFILL_COMPLETION_PARTITION.to_vec()] {
                store
                    .put_backfill(
                        account,
                        store
                            .claim_attachment(account)
                            .await
                            .expect("claim attachment"),
                        backfill_checkpoint(folder.clone(), partition, 5, None),
                    )
                    .await
                    .expect("put backfill partition");
            }
        }

        let ledger = DebtLedger::new();
        let expected_ledger = encode_ledger(&ledger);
        store
            .clear_account_checkpoints(
                &target,
                store
                    .claim_attachment(&target)
                    .await
                    .expect("claim attachment"),
                ledger,
            )
            .await
            .expect("clear account checkpoints");

        assert_eq!(count_rows(&writer, "change", "acct-a").await, 0);
        assert_eq!(count_rows(&writer, "backfill", "acct-a").await, 0);
        assert_eq!(count_rows(&writer, "change", "acct-b").await, 1);
        assert_eq!(count_rows(&writer, "backfill", "acct-b").await, 1);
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
                store
                    .claim_attachment(&account)
                    .await
                    .expect("claim attachment"),
                bifrost_sync::CheckpointTransition {
                    expected_generation: None,
                    row_tag: None,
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
                store
                    .claim_attachment(&acct_a)
                    .await
                    .expect("claim attachment"),
                change_cursor(account_scope.clone(), ProtocolKind::Gmail, 1, None),
            )
            .await
            .expect("put acct a account change");
        store
            .put_change_cursor(
                &acct_b,
                store
                    .claim_attachment(&acct_b)
                    .await
                    .expect("claim attachment"),
                change_cursor(account_scope.clone(), ProtocolKind::Gmail, 2, Some(vec![8])),
            )
            .await
            .expect("put acct b account change");
        store
            .put_change_cursor(
                &acct_a,
                store
                    .claim_attachment(&acct_a)
                    .await
                    .expect("claim attachment"),
                change_cursor(email_scope.clone(), ProtocolKind::Jmap, 3, Some(vec![1])),
            )
            .await
            .expect("put acct a email change");
        store
            .put_change_cursor(
                &acct_a,
                store
                    .claim_attachment(&acct_a)
                    .await
                    .expect("claim attachment"),
                change_cursor(email_scope.clone(), ProtocolKind::Jmap, 4, None),
            )
            .await
            .expect("replace acct a email change");
        store
            .retire_lane(
                &acct_a,
                store
                    .claim_attachment(&acct_a)
                    .await
                    .expect("claim attachment"),
                &email_scope,
                PurgeLane::Change,
                RetireExpect::Current,
            )
            .await
            .expect("delete acct a email change");

        store
            .put_backfill(
                &acct_a,
                store
                    .claim_attachment(&acct_a)
                    .await
                    .expect("claim attachment"),
                backfill_checkpoint(folder_scope.clone(), b"A".to_vec(), 10, None),
            )
            .await
            .expect("put partition A");
        store
            .put_backfill(
                &acct_a,
                store
                    .claim_attachment(&acct_a)
                    .await
                    .expect("claim attachment"),
                backfill_checkpoint(folder_scope.clone(), b"B".to_vec(), 3, Some(vec![3])),
            )
            .await
            .expect("put partition B");
        store
            .put_backfill(
                &acct_b,
                store
                    .claim_attachment(&acct_b)
                    .await
                    .expect("claim attachment"),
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
