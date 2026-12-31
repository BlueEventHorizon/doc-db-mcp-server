use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::chunker;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

#[derive(Clone)]
pub struct Store {
    writer: Arc<AsyncMutex<Connection>>,
    readers: Option<Arc<Readers>>,
}

struct Readers {
    connections: Mutex<Vec<Connection>>,
    available: Arc<Semaphore>,
}

#[derive(Serialize)]
pub struct Index {
    key: String,
    series: Option<Vec<String>>,
    doc_count: i64,
    chunk_count: i64,
    last_updated_at: String,
    last_accessed_at: String,
}

pub struct Chunk {
    pub file_id: String,
    pub heading_path: String,
    /// 本文。`local_path` から登録した文書では、DB に持たないため、読み出し直後は空で、`original::hydrate` が埋める。
    pub text: String,
    pub vector: Vec<f32>,
    pub series_keys: Option<Arc<[String]>>,
    pub record_id: i64,
    /// 実ファイルの場所。`Some` なら本文は実ファイルから復元する（SRC-01）。
    pub local_path: Option<Arc<str>>,
    pub index: usize,
    /// チャンク本文の SHA-256（SRC-03）。旧版で登録したチャンクには無い。
    pub hash: Option<String>,
    /// 登録時のチャンク分割の最大文字数（SRC-07）。旧版で登録して、まだ再同期していない record には無い（現在の設定を使う）。
    pub chunk_size: Option<usize>,
}

pub enum KeyState {
    Missing,
    Active,
    Trashed,
}

pub struct Pending {
    pub key: String,
    pub series: String,
    pub file_id: String,
    pub marked_at: String,
}

pub fn now() -> String {
    OffsetDateTime::now_utc()
        .replace_nanosecond(0)
        .expect("ナノ秒は固定の 0")
        .format(&Rfc3339)
        .expect("UTC の現在時刻を RFC3339 に整形")
}

impl Store {
    pub fn open(path: &str, dim: usize) -> Result<Self> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys=ON; PRAGMA trusted_schema=OFF; PRAGMA journal_mode=WAL;",
        )?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(include_str!("schema.sql"))?;
        let has_trashed_column: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('keys') WHERE name='trashed_at')",
            [],
            |row| row.get(0),
        )?;
        if !has_trashed_column {
            tx.execute("ALTER TABLE keys ADD COLUMN trashed_at TEXT", [])?;
        }
        // SRC-01 / SRC-03: 実ファイルの場所と、チャンク本文のハッシュ。既存の DB にも起動時に追加する。
        // SRC-05: 実ファイルの場所は series ごとに持つ（`series_keys.local_path`）。
        // 追加した時点の既存の行は、record の場所（`records.local_path`）を引き継ぐ。
        // SRC-07: 登録時のチャンク分割の最大文字数（`records.chunk_size`）。検索時の再分割に、同じ値を使う。
        // 旧版の record は NULL で、現在の設定を使う（再同期のとき、現在の設定の値に固定する。`reuse`）。
        // PRV-07: 旧 DB の最終更新日時から同期の日時は推定できない。
        for (table, column, column_type) in [
            ("records", "local_path", "TEXT"),
            ("chunks", "chunk_hash", "TEXT"),
            ("series_keys", "local_path", "TEXT"),
            ("records", "chunk_size", "INTEGER"),
            ("keys", "last_synced_at", "TEXT"),
        ] {
            let exists: bool = tx.query_row(
                &format!("SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name='{column}')"),
                [],
                |row| row.get(0),
            )?;
            if !exists {
                tx.execute(
                    &format!("ALTER TABLE {table} ADD COLUMN {column} {column_type}"),
                    [],
                )?;
                if table == "series_keys" {
                    tx.execute(
                        "UPDATE series_keys SET local_path=(SELECT local_path FROM records WHERE records.id=series_keys.record_id)",
                        [],
                    )?;
                }
            }
        }
        // FID-01: 文書の識別子の列名を `path` から `file_id` に変える。既存の DB も、起動時に一度だけ変える。
        for table in ["records", "pending_deletions"] {
            let renamed: bool = tx.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('{table}') WHERE name='path')"
                ),
                [],
                |row| row.get(0),
            )?;
            if renamed {
                tx.execute(
                    &format!("ALTER TABLE {table} RENAME COLUMN path TO file_id"),
                    [],
                )?;
            }
        }
        let invalid_dim: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM embeddings WHERE dim != ?1 OR length(vector) != dim * 4)",
            [i64::try_from(dim)?],
            |row| row.get(0),
        )?;
        ensure!(
            !invalid_dim,
            "既存の Embedding と設定の次元数または保存形式が一致しません"
        );
        tx.commit()?;
        let readers = if path == ":memory:" || path.starts_with("file:") {
            None
        } else {
            let count =
                std::thread::available_parallelism().map_or(2, |count| count.get().clamp(2, 4));
            let connections = (0..count)
                .map(|_| {
                    let reader = Connection::open_with_flags(
                        path,
                        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    )?;
                    reader.busy_timeout(Duration::from_secs(5))?;
                    reader.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")?;
                    Ok(reader)
                })
                .collect::<rusqlite::Result<_>>()?;
            Some(Arc::new(Readers {
                connections: Mutex::new(connections),
                available: Arc::new(Semaphore::new(count)),
            }))
        };
        Ok(Self {
            writer: Arc::new(AsyncMutex::new(connection)),
            readers,
        })
    }

    pub async fn run<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let mut connection = self.writer.clone().lock_owned().await;
        tokio::task::spawn_blocking(move || f(&mut connection))
            .await
            .context("SQLite の処理が中断されました")?
    }

    pub async fn read<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    {
        let Some(readers) = self.readers.clone() else {
            return self.run(f).await;
        };
        let permit = readers.available.clone().acquire_owned().await?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let mut connection = readers
                .connections
                .lock()
                .map_err(|_| anyhow::anyhow!("SQLite 読み取り接続を取得できません"))?
                .pop()
                .context("SQLite 読み取り接続がありません")?;
            let result = f(&mut connection);
            readers
                .connections
                .lock()
                .map_err(|_| anyhow::anyhow!("SQLite 読み取り接続を返却できません"))?
                .push(connection);
            result
        })
        .await
        .context("SQLite の読み取りが中断されました")?
    }
}

pub fn state(db: &Connection, key: &str) -> Result<KeyState> {
    Ok(
        match db
            .query_row("SELECT trashed_at FROM keys WHERE key=?1", [key], |row| {
                row.get::<_, Option<String>>(0)
            })
            .optional()?
        {
            None => KeyState::Missing,
            Some(None) => KeyState::Active,
            Some(Some(_)) => KeyState::Trashed,
        },
    )
}

fn require_writable(db: &Connection, key: &str) -> Result<()> {
    ensure!(
        !matches!(state(db, key)?, KeyState::Trashed),
        "ゴミ箱にある KEY を変更できません"
    );
    Ok(())
}

fn record_id(db: &Connection, key: &str, file_id: &str, hash: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT id FROM records WHERE key=?1 AND file_id=?2 AND content_hash=?3",
            params![key, file_id, hash],
            |row| row.get(0),
        )
        .optional()?)
}

/// Embedding が保存されていないチャンク。
pub struct MissingChunk {
    pub id: i64,
    pub index: usize,
    pub heading_path: String,
    /// 実ファイルから登録したチャンクでは空（本文は DB に無い）。
    pub text: String,
    /// チャンク本文の SHA-256。旧版で登録したチャンクには無い。
    pub hash: Option<String>,
}

/// 同一 KEY・パス・内容ハッシュの record の状態。
pub enum Reuse {
    /// record が無いか、保存した分割では本文を戻せない。全体を登録する。
    New,
    /// record があり、全チャンクに Embedding がある。Embedding を再計算しない (DIF-02)。
    Complete,
    /// record があるが、Embedding が欠けたチャンクがある。欠けたチャンクだけを補う。
    Incomplete {
        record_id: i64,
        total: usize,
        missing: Vec<MissingChunk>,
        /// 登録時のチャンク分割の最大文字数（SRC-07）。補うチャンクを、登録時と同じ分割で作り直すのに使う。
        /// 実ファイルが無い登録（本文を DB に持つ）は持たない。
        chunk_size: Option<usize>,
    },
}

/// 既存 record を series へ紐づけ、その Embedding の欠けを返す。
pub fn reuse(db: &mut Connection, document: &Document<'_>, content: &str) -> Result<Reuse> {
    let Document {
        key,
        series,
        file_id,
        hash,
        local_path,
        chunk_size,
    } = *document;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_writable(&tx, key)?;
    let Some(id) = record_id(&tx, key, file_id, hash)? else {
        return Ok(Reuse::New);
    };
    // SRC-07: 登録時の大きさを持たない、実ファイルを指す旧版の record は、この再同期で、現在の設定の値に固定する
    // （再同期は Embedding が揃っていればスキップされ、`save` を通らないので、ここで書かないと、永久に空のまま、
    // 設定を変えたときに本文を復元できなくなる）。設定を既に変えた後は、登録時の値とは限らない。
    tx.execute(
        "UPDATE records SET chunk_size=?2 WHERE id=?1 AND chunk_size IS NULL AND local_path IS NOT NULL",
        params![id, i64::try_from(chunk_size)?],
    )?;
    // SRC-01 / SRC-05: 本文の直接登録と実ファイルの登録が同じ record を共有できる。
    // 旧版（チャンクのハッシュがない）は DB の本文を引き続き使う（SRC-06）。
    let (was_file, stored_size, legacy): (bool, Option<i64>, bool) = tx.query_row(
        "SELECT local_path IS NOT NULL,chunk_size,
            EXISTS(SELECT 1 FROM chunks WHERE record_id=?1 AND chunk_hash IS NULL)
         FROM records WHERE id=?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let location = local_path.filter(|_| !legacy);
    if was_file && location.is_none() {
        let size = stored_size
            .map(usize::try_from)
            .transpose()?
            .unwrap_or(chunk_size);
        let chunks = chunker::split(content, size)?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chunks WHERE record_id=?1",
            [id],
            |row| row.get(0),
        )?;
        // 分割が保存時と合わないときは、ここまでの変更を捨て（rollback）、全体を登録し直す。
        if usize::try_from(count)? != chunks.len() {
            return Ok(Reuse::New);
        }
        let mut update = tx.prepare_cached(
            "UPDATE chunks SET text=?1 WHERE record_id=?2 AND chunk_index=?3 AND chunk_hash=?4 AND heading_path=?5"
        )?;
        for (index, chunk) in chunks.iter().enumerate() {
            let updated = update.execute(params![
                chunk.text,
                id,
                i64::try_from(index)?,
                chunker::sha256_hex(&chunk.text),
                chunk.heading_path
            ])?;
            if updated != 1 {
                return Ok(Reuse::New);
            }
        }
    }
    if was_file || location.is_some() {
        tx.execute(
            "UPDATE records SET local_path=?2 WHERE id=?1",
            params![id, location],
        )?;
    }
    attach(&tx, key, series, file_id, id, location)?;
    if location.is_some() {
        // 本文を必要とする series が残っている間だけ DB に本文を保持する。
        tx.execute(
            "UPDATE chunks SET text='' WHERE record_id=?1 AND text!='' AND NOT EXISTS
            (SELECT 1 FROM series_keys WHERE record_id=?1 AND local_path IS NULL)",
            [id],
        )?;
    }
    let missing = {
        let mut stmt = tx.prepare_cached(
            "SELECT c.id,c.chunk_index,c.heading_path,c.text,c.chunk_hash FROM chunks c
             WHERE c.record_id=?1 AND NOT EXISTS (SELECT 1 FROM embeddings e WHERE e.chunk_id=c.id)
             ORDER BY c.chunk_index",
        )?;
        stmt.query_map([id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?
        .map(|row| {
            let (id, index, heading_path, text, hash) = row?;
            Ok(MissingChunk {
                id,
                index: usize::try_from(index)?,
                heading_path,
                text,
                hash,
            })
        })
        .collect::<Result<Vec<_>>>()?
    };
    let reuse = if missing.is_empty() {
        Reuse::Complete
    } else {
        let total: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chunks WHERE record_id=?1",
            [id],
            |row| row.get(0),
        )?;
        let stored: Option<i64> =
            tx.query_row("SELECT chunk_size FROM records WHERE id=?1", [id], |row| {
                row.get(0)
            })?;
        Reuse::Incomplete {
            record_id: id,
            total: usize::try_from(total)?,
            missing,
            chunk_size: stored.map(usize::try_from).transpose()?,
        }
    };
    tx.commit()?;
    Ok(reuse)
}

/// 欠けていたチャンクの Embedding だけを保存する。
pub fn fill_vectors(
    db: &mut Connection,
    key: &str,
    record_id: i64,
    vectors: Vec<(i64, Vec<f32>)>,
) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_writable(&tx, key)?;
    {
        let mut insert = tx.prepare_cached(
            "INSERT OR REPLACE INTO embeddings (chunk_id,vector,dim) VALUES (?1,?2,?3)",
        )?;
        for (chunk_id, vector) in vectors {
            let blob: Vec<u8> = vector
                .iter()
                .flat_map(|value| value.to_le_bytes())
                .collect();
            insert.execute(params![chunk_id, blob, i64::try_from(vector.len())?])?;
        }
    }
    let timestamp = now();
    tx.execute(
        "UPDATE records SET updated_at=?2 WHERE id=?1",
        params![record_id, timestamp],
    )?;
    tx.execute(
        "UPDATE keys SET last_updated_at=?2 WHERE key=?1",
        params![key, timestamp],
    )?;
    tx.commit()?;
    Ok(())
}

/// 登録する文書（record）の識別と、実ファイルの場所。
pub struct Document<'a> {
    pub key: &'a str,
    pub series: &'a str,
    pub file_id: &'a str,
    pub hash: &'a str,
    /// 実ファイルの場所。`Some` なら、本文を DB に持たない（SRC-01）。
    pub local_path: Option<&'a str>,
    /// 登録時のチャンク分割の最大文字数（SRC-07）。
    pub chunk_size: usize,
}

pub fn save(
    db: &mut Connection,
    document: &Document<'_>,
    chunks: Vec<chunker::Chunk>,
    vectors: Vec<Option<Vec<f32>>>,
) -> Result<()> {
    let Document {
        key,
        series,
        file_id,
        hash,
        local_path,
        chunk_size,
    } = *document;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_writable(&tx, key)?;
    let timestamp = now();
    let id: i64 = tx.query_row(
        "INSERT INTO records (key,file_id,content_hash,created_at,updated_at,local_path,chunk_size) VALUES (?1,?2,?3,?4,?4,?5,?6)
         ON CONFLICT (key,file_id,content_hash) DO UPDATE SET updated_at=excluded.updated_at,local_path=excluded.local_path,chunk_size=excluded.chunk_size
         RETURNING id",
        params![key, file_id, hash, timestamp, local_path, i64::try_from(chunk_size)?],
        |row| row.get(0),
    )?;
    tx.execute("DELETE FROM chunks WHERE record_id=?1", [id])?;
    {
        // 分割変更で作り直す場合も、本文を直接登録した別の series の本文を失わない。
        let keep_text = local_path.is_none() || tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM series_keys WHERE record_id=?1 AND series!=?2 AND local_path IS NULL)",
            params![id, series], |row| row.get::<_, bool>(0),
        )?;
        let mut insert_chunk = tx.prepare_cached(
            "INSERT INTO chunks (record_id,chunk_index,heading_path,text,chunk_hash) VALUES (?1,?2,?3,?4,?5) RETURNING id"
        )?;
        let mut insert_vector =
            tx.prepare_cached("INSERT INTO embeddings (chunk_id,vector,dim) VALUES (?1,?2,?3)")?;
        for (index, (chunk, vector)) in chunks.into_iter().zip(vectors).enumerate() {
            let stored_text = if keep_text { &chunk.text } else { "" };
            let chunk_id: i64 = insert_chunk.query_row(
                params![
                    id,
                    i64::try_from(index)?,
                    chunk.heading_path,
                    stored_text,
                    chunker::sha256_hex(&chunk.text)
                ],
                |row| row.get(0),
            )?;
            if let Some(vector) = vector {
                let blob: Vec<u8> = vector
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect();
                insert_vector.execute(params![chunk_id, blob, i64::try_from(vector.len())?])?;
            }
        }
    }
    tx.execute(
        "INSERT INTO keys (key,doc_count,last_accessed_at,last_updated_at) VALUES (?1,0,?2,?2)
         ON CONFLICT(key) DO UPDATE SET last_updated_at=excluded.last_updated_at",
        params![key, timestamp],
    )?;
    attach(&tx, key, series, file_id, id, local_path)?;
    tx.commit()?;
    Ok(())
}

/// record を series へ紐づける。`local_path` があれば、その series の実ファイルの場所として記録する（SRC-05）。
fn attach(
    tx: &Transaction<'_>,
    key: &str,
    series: &str,
    file_id: &str,
    id: i64,
    local_path: Option<&str>,
) -> Result<()> {
    tx.execute(
        "INSERT INTO series_keys (record_id,series,local_path) VALUES (?1,?2,?3)
         ON CONFLICT (record_id,series) DO UPDATE SET local_path=excluded.local_path",
        params![id, series, local_path],
    )?;
    tx.execute(
        "DELETE FROM series_keys WHERE series=?3 AND record_id IN
         (SELECT id FROM records WHERE key=?1 AND file_id=?2 AND id!=?4)",
        params![key, file_id, series, id],
    )?;
    delete_orphans(tx, key, file_id)?;
    tx.execute(
        "DELETE FROM pending_deletions WHERE key=?1 AND file_id=?2 AND series=?3",
        params![key, file_id, series],
    )?;
    update_count(tx, key)
}

fn delete_orphans(db: &Connection, key: &str, file_id: &str) -> Result<usize> {
    Ok(db.execute(
        "DELETE FROM records WHERE key=?1 AND file_id=?2 AND NOT EXISTS
         (SELECT 1 FROM series_keys WHERE record_id=records.id)",
        params![key, file_id],
    )?)
}

fn update_count(db: &Connection, key: &str) -> Result<()> {
    db.execute(
        "UPDATE keys SET doc_count=(SELECT COUNT(DISTINCT file_id) FROM records WHERE key=?1) WHERE key=?1",
        [key],
    )?;
    Ok(())
}

pub fn touch(db: &Connection, key: &str) -> Result<()> {
    db.execute(
        "UPDATE keys SET last_accessed_at=?2 WHERE key=?1",
        params![key, now()],
    )?;
    Ok(())
}

/// `query` が 1 回の読み取りで得る、KEY の状態と検索対象のチャンク（QRY-LCK-01、設計 §4.6）。
pub enum QueryChunks {
    Missing,
    Trashed,
    Active(Vec<Chunk>),
}

/// KEY の状態の判定と、検索対象のチャンクの取得を、同じ読み取りトランザクション（WAL のスナップショット）で行う。
/// 判定から取得までの間に、KEY のゴミ箱投入や最終処分が割り込んでも、判定とチャンクが食い違わない。
/// KEY ロックを取らずに済ませるための前提である。ゴミ箱の KEY のチャンクは読まない。
pub fn query_chunks(
    db: &mut Connection,
    key: &str,
    series: &str,
    with_vectors: bool,
) -> Result<QueryChunks> {
    let tx = db.transaction()?;
    Ok(match state(&tx, key)? {
        KeyState::Missing => QueryChunks::Missing,
        KeyState::Trashed => QueryChunks::Trashed,
        KeyState::Active => QueryChunks::Active(read_chunks(&tx, key, series, with_vectors)?),
    })
}

fn read_chunks(
    tx: &rusqlite::Transaction,
    key: &str,
    series: &str,
    with_vectors: bool,
) -> Result<Vec<Chunk>> {
    let mut series_by_record: HashMap<i64, Vec<String>> = HashMap::new();
    {
        let mut stmt = tx.prepare_cached(
            "SELECT s.record_id,s.series FROM series_keys s JOIN records r ON r.id=s.record_id
             WHERE r.key=?1 ORDER BY s.record_id,s.series",
        )?;
        for row in stmt.query_map([key], |row| Ok((row.get(0)?, row.get(1)?)))? {
            let (id, name) = row?;
            series_by_record.entry(id).or_default().push(name);
        }
    }
    let shared: HashMap<_, Arc<[String]>> = series_by_record
        .into_iter()
        .map(|(id, series)| (id, series.into()))
        .collect();
    let mut stmt = tx.prepare_cached(
        // SRC-05: 問い合わせの series の場所を使う。本文も series の場所も無い旧データは record の場所で復元する。
        "SELECT r.id,r.file_id,c.heading_path,c.text,e.vector,CASE WHEN sk.record_id IS NULL OR c.text='' THEN COALESCE(sk.local_path,r.local_path)
              ELSE sk.local_path END,c.chunk_index,c.chunk_hash,r.chunk_size
         FROM records r JOIN chunks c ON c.record_id=r.id
         LEFT JOIN series_keys sk ON sk.record_id=r.id AND sk.series=?2
         LEFT JOIN embeddings e ON e.chunk_id=c.id AND ?3
         WHERE r.key=?1 AND (?2='' OR EXISTS (SELECT 1 FROM series_keys s WHERE s.record_id=r.id AND s.series=?2))
         ORDER BY c.id"
    )?;
    let mut rows = stmt.query(params![key, series, with_vectors])?;
    let mut chunks = Vec::new();
    let mut locations: HashMap<i64, Option<Arc<str>>> = HashMap::new();
    while let Some(row) = rows.next()? {
        let id = row.get::<_, i64>(0)?;
        let blob: Option<Vec<u8>> = row.get(4)?;
        let vector = blob.unwrap_or_default();
        let (words, remainder) = vector.as_chunks::<4>();
        ensure!(remainder.is_empty(), "Embedding BLOB の長さが不正です");
        let local_path = match locations.get(&id) {
            Some(shared) => shared.clone(),
            None => {
                let shared = row.get::<_, Option<String>>(5)?.map(Arc::<str>::from);
                locations.insert(id, shared.clone());
                shared
            }
        };
        chunks.push(Chunk {
            file_id: row.get(1)?,
            heading_path: row.get(2)?,
            text: row.get(3)?,
            vector: words.iter().copied().map(f32::from_le_bytes).collect(),
            series_keys: shared.get(&id).cloned(),
            record_id: id,
            local_path,
            index: usize::try_from(row.get::<_, i64>(6)?)?,
            hash: row.get(7)?,
            chunk_size: row
                .get::<_, Option<i64>>(8)?
                .map(usize::try_from)
                .transpose()?,
        });
    }
    Ok(chunks)
}

pub fn indexes(db: &mut Connection) -> Result<Vec<Index>> {
    let tx = db.transaction()?;
    let mut indexes = {
        let mut stmt = tx.prepare_cached(
            "SELECT k.key,k.doc_count,k.last_updated_at,k.last_accessed_at,COUNT(c.id)
             FROM keys k LEFT JOIN records r ON r.key=k.key LEFT JOIN chunks c ON c.record_id=r.id
             WHERE k.trashed_at IS NULL GROUP BY k.key ORDER BY k.key",
        )?;
        stmt.query_map([], |row| {
            Ok(Index {
                key: row.get(0)?,
                doc_count: row.get(1)?,
                last_updated_at: row.get(2)?,
                last_accessed_at: row.get(3)?,
                chunk_count: row.get(4)?,
                series: None,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut stmt = tx.prepare_cached(
        "SELECT DISTINCT s.series FROM records r JOIN series_keys s ON s.record_id=r.id WHERE r.key=?1 ORDER BY s.series"
    )?;
    for index in &mut indexes {
        let series = stmt
            .query_map([&index.key], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !series.is_empty() {
            index.series = Some(series);
        }
    }
    Ok(indexes)
}

pub fn delete_file_ids(
    db: &mut Connection,
    key: &str,
    series: &str,
    file_ids: &[String],
) -> Result<(usize, Vec<String>)> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_writable(&tx, key)?;
    let mut present = Vec::new();
    let mut missing = Vec::new();
    for file_id in file_ids {
        // DEL-02: 存在判定は series 単位。指定の series に紐づく record が無い file_id は、
        // 別の series にだけ存在していても、存在しない file_id として扱う。
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM records r JOIN series_keys s ON s.record_id=r.id
             WHERE r.key=?1 AND r.file_id=?2 AND s.series=?3)",
            params![key, file_id, series],
            |row| row.get(0),
        )?;
        if !exists {
            missing.push(file_id.clone());
        } else {
            present.push(file_id);
        }
    }
    for file_id in &present {
        tx.execute(
            "DELETE FROM series_keys WHERE series=?3 AND record_id IN (SELECT id FROM records WHERE key=?1 AND file_id=?2)",
            params![key, file_id, series],
        )?;
        delete_orphans(&tx, key, file_id)?;
    }
    update_count(&tx, key)?;
    tx.commit()?;
    Ok((present.len(), missing))
}

fn delete_series_tx(tx: &Transaction<'_>, key: &str, series: &str) -> Result<(usize, usize)> {
    let removed = tx.execute(
        "DELETE FROM records WHERE key=?1
         AND EXISTS (SELECT 1 FROM series_keys WHERE record_id=records.id AND series=?2)
         AND NOT EXISTS (SELECT 1 FROM series_keys WHERE record_id=records.id AND series!=?2)",
        params![key, series],
    )?;
    let updated = tx.execute(
        "DELETE FROM series_keys WHERE series=?2 AND record_id IN (SELECT id FROM records WHERE key=?1)",
        params![key, series],
    )?;
    tx.execute(
        "DELETE FROM pending_deletions WHERE key=?1 AND series=?2 AND file_id=''",
        params![key, series],
    )?;
    update_count(tx, key)?;
    Ok((removed, updated))
}

pub fn delete_series(db: &mut Connection, key: &str, series: &str) -> Result<(usize, usize)> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_writable(&tx, key)?;
    let counts = delete_series_tx(&tx, key, series)?;
    tx.commit()?;
    Ok(counts)
}

pub fn schedule(db: &Connection, key: &str, series: &str) -> Result<bool> {
    require_writable(db, key)?;
    Ok(db.execute(
        "INSERT INTO pending_deletions (key,series,file_id,marked_at) VALUES (?1,?2,'',?3) ON CONFLICT DO NOTHING",
        params![key, series, now()],
    )? == 0)
}

pub fn sync_file_ids(
    db: &mut Connection,
    key: &str,
    series: &str,
    desired: &HashSet<String>,
    all_documents_succeeded: bool,
) -> Result<usize> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_writable(&tx, key)?;
    let current = {
        let mut stmt = tx.prepare_cached(
            "SELECT DISTINCT r.file_id FROM records r JOIN series_keys s ON s.record_id=r.id WHERE r.key=?1 AND s.series=?2"
        )?;
        stmt.query_map(params![key, series], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut marked = 0;
    for file_id in current.iter().filter(|file_id| !desired.contains(*file_id)) {
        tx.execute(
            "DELETE FROM series_keys WHERE series=?3 AND record_id IN (SELECT id FROM records WHERE key=?1 AND file_id=?2)",
            params![key, file_id, series],
        )?;
        let orphaned: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM records r WHERE r.key=?1 AND r.file_id=?2
             AND NOT EXISTS (SELECT 1 FROM series_keys WHERE record_id=r.id))",
            params![key, file_id],
            |row| row.get(0),
        )?;
        if orphaned {
            tx.execute(
                "INSERT INTO pending_deletions (key,series,file_id,marked_at) VALUES (?1,?2,?3,?4) ON CONFLICT DO NOTHING",
                params![key, series, file_id, now()],
            )?;
            marked += 1;
        }
    }
    tx.execute(
        "DELETE FROM pending_deletions WHERE key=?1 AND series=?2 AND file_id=''",
        params![key, series],
    )?;
    if all_documents_succeeded {
        tx.execute(
            "UPDATE keys SET last_synced_at=?2 WHERE key=?1",
            params![key, now()],
        )?;
    }
    tx.commit()?;
    Ok(marked)
}

pub fn trashed(db: &Connection) -> Result<Vec<(String, String)>> {
    let mut stmt = db.prepare_cached(
        "SELECT key,trashed_at FROM keys WHERE trashed_at IS NOT NULL ORDER BY trashed_at,key",
    )?;
    Ok(stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

pub fn set_trash(db: &Connection, key: &str, timestamp: Option<&str>) -> Result<bool> {
    Ok(db.execute(
        "UPDATE keys SET trashed_at=?2 WHERE key=?1 AND (trashed_at IS NULL) != (?2 IS NULL)",
        params![key, timestamp],
    )? == 1)
}

/// ゴミ箱の KEY を物理削除する。削除したら true（投入時刻が変わっていて対象外なら false）。
pub fn delete_trashed(db: &mut Connection, key: &str, trashed_at: &str) -> Result<bool> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let deleted = tx.execute(
        "DELETE FROM keys WHERE key=?1 AND trashed_at=?2",
        params![key, trashed_at],
    )?;
    if deleted != 0 {
        tx.execute("DELETE FROM records WHERE key=?1", [key])?;
        tx.execute("DELETE FROM pending_deletions WHERE key=?1", [key])?;
    }
    tx.commit()?;
    Ok(deleted != 0)
}

pub fn pending(db: &Connection) -> Result<Vec<Pending>> {
    let mut stmt = db.prepare_cached(
        "SELECT key,series,file_id,marked_at FROM pending_deletions ORDER BY marked_at",
    )?;
    Ok(stmt
        .query_map([], |row| {
            Ok(Pending {
                key: row.get(0)?,
                series: row.get(1)?,
                file_id: row.get(2)?,
                marked_at: row.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?)
}

/// 削除予約を回収する。回収したら true（予約が解除済み・ゴミ箱の KEY の予約で、対象外なら false）。
pub fn sweep_pending(db: &mut Connection, entry: Pending) -> Result<bool> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let params = params![entry.key, entry.series, entry.file_id, entry.marked_at];
    let active: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM pending_deletions p WHERE p.key=?1 AND p.series=?2 AND p.file_id=?3 AND p.marked_at=?4
         AND NOT EXISTS (SELECT 1 FROM keys k WHERE k.key=p.key AND k.trashed_at IS NOT NULL))",
        params, |row| row.get(0),
    )?;
    if active {
        if entry.file_id.is_empty() {
            delete_series_tx(&tx, &entry.key, &entry.series)?;
        } else {
            delete_orphans(&tx, &entry.key, &entry.file_id)?;
            update_count(&tx, &entry.key)?;
        }
        tx.execute(
            "DELETE FROM pending_deletions WHERE key=?1 AND series=?2 AND file_id=?3 AND marked_at=?4",
            params,
        )?;
    }
    tx.commit()?;
    Ok(active)
}

/// 指紋が同じモデルの値とみなすコサイン類似度の下限（DES-004 §6.4）。
/// 0.999 で確定した（TBD-403）。`scripts/local/measure_fingerprint.py` の測定で、同じモデルは起動し直しても
/// 類似度 1.0 で、0.999 はそれに余裕を持たせた値である。別のチップや CPU 版での揺れは測っていない
/// （根拠は DES-004 §6.4）。
pub const FINGERPRINT_MIN_SIMILARITY: f64 = 0.999;

/// [モデルの識別子] を照合し、記録が無ければ記録する（EMB-404・EMB-406・EMB-407）。
/// 戻り値は、記録したなら `true`。食い違えば、違いを示すエラーを返す（起動を中止する）。
pub fn verify_or_record_identity(
    db: &mut Connection,
    identity: &[(&'static str, String)],
    fingerprint: &[f32],
) -> Result<bool> {
    ensure!(
        fingerprint.iter().all(|value| value.is_finite())
            && fingerprint.iter().any(|value| *value != 0.0),
        "モデルの指紋が空、ゼロベクトル、または非有限の値を含むため照合できません"
    );
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let recorded: Vec<(String, String)> = {
        let mut statement = tx.prepare("SELECT name, value FROM model_identity")?;
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let fingerprint_json = serde_json::to_string(fingerprint)?;
    if recorded.is_empty() {
        for (name, value) in identity {
            tx.execute(
                "INSERT INTO model_identity (name, value) VALUES (?1, ?2)",
                rusqlite::params![name, value],
            )?;
        }
        tx.execute(
            "INSERT INTO model_identity (name, value) VALUES ('fingerprint', ?1)",
            [&fingerprint_json],
        )?;
        tx.commit()?;
        return Ok(true);
    }
    const GUIDANCE: &str = "DB を作り直す（DB のファイルを移して、各 KEY を同期し直す）か、設定を記録に合わせて戻してください";
    let lookup = |name: &str| {
        recorded
            .iter()
            .find(|(recorded_name, _)| recorded_name == name)
            .map(|(_, value)| value.as_str())
    };
    let mut differences = Vec::new();
    for (name, value) in identity {
        match lookup(name) {
            Some(recorded_value) if recorded_value == value => {}
            recorded_value => differences.push(format!(
                "{name}: 記録={} 設定={value:?}",
                recorded_value.map_or_else(|| "（なし）".to_owned(), |v| format!("{v:?}"))
            )),
        }
    }
    ensure!(
        differences.is_empty(),
        "DB に記録したモデルの識別子が設定と一致しません（{}）。{GUIDANCE}",
        differences.join("、")
    );
    let recorded_fingerprint: Vec<f32> = serde_json::from_str(
        lookup("fingerprint").context("DB にモデルの指紋が記録されていません")?,
    )
    .context("DB に記録したモデルの指紋を読めません")?;
    let similarity = cosine_similarity(&recorded_fingerprint, fingerprint);
    ensure!(
        similarity >= FINGERPRINT_MIN_SIMILARITY,
        "モデルの指紋が DB の記録と一致しません（類似度 {similarity:.4}、下限 {FINGERPRINT_MIN_SIMILARITY}）。同じ名前で別のモデルが動いている可能性があります。{GUIDANCE}"
    );
    tx.commit()?;
    Ok(false)
}

fn cosine_similarity(a: &[f32], b: &[f32]) -> f64 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut norm_a, mut norm_b) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }
    dot / (norm_a.sqrt() * norm_b.sqrt())
}

/// KEY の最後に成功した同期の時刻（PRV-07）。記録がなければ `None`。
pub fn last_synced_at(db: &Connection, key: &str) -> Result<Option<String>> {
    Ok(db
        .query_row(
            "SELECT last_synced_at FROM keys WHERE key=?1",
            [key],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}
