use anyhow::{Context, Result, ensure};
use rmcp::{
    RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ErrorCode, ErrorData,
        Implementation, ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig,
        Tool,
    },
    service::RequestContext,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::Path,
    sync::{Arc, LazyLock, Mutex, Weak},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, Semaphore, watch};

use crate::{
    VERSION, chunker, config,
    network::{self, Fetcher, Inference},
    original, search,
    store::{self, KeyState, Reuse, Store},
};

type ToolResult = Result<Value, ErrorData>;
const MAX_RUNNING_SYNC_JOBS: usize = 8;

#[derive(Clone)]
pub struct Server(Arc<State>);

struct State {
    config: config::Config,
    store: Store,
    fetcher: Fetcher,
    inference: Inference,
    locks: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    jobs: Mutex<Jobs>,
    job_capacity: Arc<Semaphore>,
    shutdown: watch::Sender<bool>,
}

#[derive(Default)]
struct Jobs {
    states: HashMap<String, Job>,
    completed: VecDeque<String>,
}

#[derive(Clone, Serialize)]
struct Job {
    status: &'static str,
    processed: usize,
    skipped: usize,
    failed: usize,
    deleted_paths_marked: usize,
    /// 失敗の文言。エラーがないときも、省略せず空の配列で返す（SYN-06）。
    errors: Vec<String>,
    /// 失敗した文書ごとの識別子。`done` でも Embedding に失敗した文書があれば含まれる。
    document_errors: Vec<JobDocumentError>,
    /// `failed` のときの失敗の識別子。
    #[serde(skip_serializing_if = "Option::is_none")]
    code: Option<&'static str>,
}

/// 同期ジョブの文書ごとの失敗。機械で読む形式（文言は `errors` にある）。
#[derive(Clone, Serialize)]
struct JobDocumentError {
    file_id: String,
    /// `file_id` と同じ値（互換のための別名。FID-01）。
    path: String,
    code: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped_chunks: Vec<usize>,
}

#[derive(Deserialize, JsonSchema)]
struct Document {
    /// KEY と series の中で文書を識別する ID（FID-01）。`path` と同じ意味で、どちらを指定してもよい（両方なら同じ値）。
    #[serde(default)]
    file_id: String,
    /// `file_id` の別名（互換のため）。
    #[serde(default)]
    path: String,
    /// Markdown 本文。url と local_path とは排他。
    #[serde(default)]
    content: String,
    /// 文書取得元の HTTP(S) URL。content と local_path とは排他。
    #[serde(default)]
    url: String,
    /// サーバーが読み取る絶対パス。通常ファイル、10 MiB 以下。content と url とは排他。
    #[serde(default)]
    local_path: String,
    #[serde(default, rename = "hash")]
    _hash: String,
}

impl Document {
    /// 文書の ID（FID-01）。`file_id` と `path` は同じ識別子の 2 つの名前で、どちらを指定してもよい。
    /// 両方を指定するなら、同じ値でなければならない。どちらも無い（空）のはエラー。
    fn resolve_file_id(&self) -> Result<String> {
        ensure!(
            self.file_id.is_empty() || self.path.is_empty() || self.file_id == self.path,
            "file_id と path は同じ識別子の別名です。異なる値は指定できません"
        );
        let file_id = self.file_id_or_path();
        ensure!(!file_id.is_empty(), "file_id（または path）は必須です");
        Ok(file_id)
    }

    /// エラーの報告や一覧の突き合わせに使う ID。検証はしない（`file_id` を優先し、無ければ `path`）。
    fn file_id_or_path(&self) -> String {
        if self.file_id.is_empty() {
            self.path.clone()
        } else {
            self.file_id.clone()
        }
    }
}

/// `file_ids` と `paths`（同じ意味の 2 つの名前）から、切り離す ID の一覧を決める。
fn resolve_file_ids(file_ids: &[String], paths: &[String]) -> Result<Vec<String>, &'static str> {
    if !file_ids.is_empty() && !paths.is_empty() && file_ids != paths {
        return Err("file_ids と paths は同じ意味の別名です。異なる値は指定できません");
    }
    let chosen = if file_ids.is_empty() { paths } else { file_ids };
    if chosen.is_empty() {
        return Err("file_ids（または paths）は必須です");
    }
    Ok(chosen.to_vec())
}

#[derive(Deserialize, JsonSchema)]
struct DocumentsInput {
    key: String,
    series: String,
    documents: Vec<Document>,
}

#[derive(Deserialize, JsonSchema)]
struct KeyInput {
    key: String,
}

#[derive(Deserialize, JsonSchema)]
struct SeriesInput {
    key: String,
    series: String,
}

#[derive(Deserialize, JsonSchema)]
struct DeleteInput {
    key: String,
    series: String,
    /// 切り離す文書の ID（FID-01）。`paths` と同じ意味で、どちらを指定してもよい（両方なら同じ値）。
    #[serde(default)]
    file_ids: Vec<String>,
    /// `file_ids` の別名（互換のため）。
    #[serde(default)]
    paths: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
struct QueryInput {
    key: String,
    /// 自然言語、固有名詞、または識別子。
    query: String,
    /// 省略時は全 series を対象とする。
    #[serde(default)]
    series: String,
    /// all (既定), rerank, emb, lex, grep, hybrid のいずれか。
    #[serde(default)]
    mode: String,
    /// 各 signal（emb・lex）が拾うチャンクの上位件数。省略時（0 以下を含む）は 10。
    /// all / rerank は、加えて、文書の順位が上位 min(top_n, 7) 件に入る文書の最良のチャンクも拾い、
    /// 各 signal の候補を合算して返すため、返却件数はこれを超え得る。
    /// emb / lex / grep / hybrid は、この件数で打ち切る。
    #[serde(default)]
    top_n: i64,
    /// 全文一致（grep）で、追加で探す語。形では見分けられない固有名（日本語の固有名詞など）だけを指定する。
    /// 一般語は指定しない（ほぼ全チャンクが一致して候補が膨らむ）。
    /// all / rerank は、質問から自動で検出した特殊な語（ID・ファイル名・識別子）と、
    /// 質問の中の引用符で囲まれた語句も grep する。ここに指定した語は、必ず grep する。
    /// mode=grep は query 全体を grep する。
    #[serde(default)]
    literals: Vec<String>,
    /// true のとき、all / rerank は、質問の Embedding に失敗しても、エラーにせず、
    /// BM25 と grep の結果を返す（warnings に記録する）。省略時（false）は、従来どおり EMBEDDING_FAILED のエラー。
    /// emb / hybrid は、この指定によらず、エラーになる。
    #[serde(default)]
    lexical_fallback: bool,
}

#[derive(Deserialize, JsonSchema)]
struct JobInput {
    job_id: String,
}

#[derive(Deserialize, JsonSchema)]
struct EmptyInput {}

#[derive(Default, Serialize)]
struct UpsertResult {
    processed: usize,
    skipped: usize,
    failed: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    errors: Vec<DocumentError>,
}

#[derive(Serialize)]
struct DocumentError {
    file_id: String,
    /// `file_id` と同じ値（互換のための別名。FID-01）。
    path: String,
    error: String,
    /// 失敗の識別子（`EMBEDDING_FAILED` / `INTERNAL_ERROR`）。
    code: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    skipped_chunks: Vec<usize>,
}

/// Embedding の取得結果。`vectors` は入力と同じ長さで、失敗した位置は `None`。
struct Embedded {
    vectors: Vec<Option<Vec<f32>>>,
    failed: Vec<usize>,
    error: String,
}

impl Embedded {
    /// 失敗があれば文書の失敗として返す。`chunk_index` は入力の位置をチャンクの番号へ変える。
    fn failure(
        &self,
        file_id: &str,
        chunk_index: impl Fn(usize) -> usize,
    ) -> Option<DocumentError> {
        (!self.failed.is_empty()).then(|| DocumentError {
            file_id: file_id.to_owned(),
            path: file_id.to_owned(),
            error: self.error.clone(),
            code: EMBEDDING_FAILED,
            skipped_chunks: self
                .failed
                .iter()
                .map(|&position| chunk_index(position))
                .collect(),
        })
    }
}

enum UpsertOutcome {
    Skipped,
    Processed(Option<DocumentError>),
}

fn invalid(message: impl Into<std::borrow::Cow<'static, str>>) -> ErrorData {
    ErrorData::invalid_params(message, None)
}

const EMBEDDING_FAILED: &str = "EMBEDDING_FAILED";
const INTERNAL_ERROR: &str = "INTERNAL_ERROR";

/// 識別子を持つ失敗。原因の鎖に載せ、`error_code` が読む。
#[derive(Debug)]
struct Coded {
    code: &'static str,
    message: String,
}

impl std::fmt::Display for Coded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Coded {}

/// 失敗の原因の鎖から識別子を決める。該当が無ければ `INTERNAL_ERROR`。
fn error_code(error: &anyhow::Error) -> &'static str {
    error
        .chain()
        .find_map(|cause| {
            if let Some(coded) = cause.downcast_ref::<Coded>() {
                Some(coded.code)
            } else if cause.is::<network::EmbeddingFailed>() {
                Some(EMBEDDING_FAILED)
            } else {
                None
            }
        })
        .unwrap_or(INTERNAL_ERROR)
}

/// key_error 由来の MCP エラーを、識別子を保つ anyhow エラーへ変える。
fn coded(error: ErrorData) -> anyhow::Error {
    let code = match error.data.as_ref().and_then(|data| data["code"].as_str()) {
        Some("KEY_NOT_FOUND") => "KEY_NOT_FOUND",
        Some("KEY_TRASHED") => "KEY_TRASHED",
        _ => INTERNAL_ERROR,
    };
    anyhow::Error::new(Coded {
        code,
        message: error.message.into_owned(),
    })
}

fn internal(error: anyhow::Error) -> ErrorData {
    tracing::error!(%error, "MCP ツールの処理に失敗しました");
    // 数値の code は互換のため -32603 のまま。判別の正本は data.code。
    match error_code(&error) {
        EMBEDDING_FAILED => {
            let status = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<network::EmbeddingFailed>())
                .and_then(network::EmbeddingFailed::http_status);
            let data = match status {
                Some(status) => json!({"code": EMBEDDING_FAILED, "http_status": status}),
                None => json!({"code": EMBEDDING_FAILED}),
            };
            ErrorData::internal_error(
                "EMBEDDING_FAILED: 選んだ provider（openai / local）から Embedding を取得できませんでした。サーバーログを確認してください",
                Some(data),
            )
        }
        code => ErrorData::internal_error(
            format!("{code}: サーバー側の処理に失敗しました。サーバーログを確認してください"),
            Some(json!({"code": code})),
        ),
    }
}

fn internal_text(message: &'static str) -> ErrorData {
    ErrorData::internal_error(
        format!("{INTERNAL_ERROR}: {message}"),
        Some(json!({"code": INTERNAL_ERROR})),
    )
}

fn key_error(key: &str, code: &'static str, number: i32, detail: &str) -> ErrorData {
    ErrorData::new(
        ErrorCode(number),
        format!("{code}: key {key:?} {detail}"),
        Some(json!({"code": code, "key": key})),
    )
}

fn require_key(key: &str) -> Result<(), ErrorData> {
    if key.is_empty() {
        Err(invalid("key は必須です"))
    } else {
        Ok(())
    }
}

/// KEY の状態が操作を拒否するものなら、その識別子つきのエラーを返す（ERR-01）。
fn state_error(key: &str, state: &KeyState, must_exist: bool) -> Option<ErrorData> {
    match state {
        KeyState::Missing if must_exist => {
            Some(key_error(key, "KEY_NOT_FOUND", -31001, "が存在しません"))
        }
        KeyState::Trashed => Some(key_error(
            key,
            "KEY_TRASHED",
            -31002,
            "はゴミ箱にあります。restore_index で復活してください",
        )),
        _ => None,
    }
}

/// 選んだ provider と理由を、起動のログに出す（DES-004 M-16・PRV-06）。
/// `auto` で `local` へ切り替えたときは WARN、それ以外（明示・キーが無い・動作テストに合格）は INFO。
/// 起動の手順（`Server::start`）から分けてあるのは、ログの水準と内容を、OpenAI の接続先を差し替えた
/// 推論窓口で確かめられるようにするため（振る舞いは分ける前と同じ）。
pub(crate) fn log_selection(inference: &Inference) {
    if inference.switched() {
        tracing::warn!(
            provider = inference.provider().as_str(),
            reason = inference.reason(),
            "provider を決めました（OpenAI の動作テストに合格しないため local へ切り替えました）"
        );
    } else {
        tracing::info!(
            provider = inference.provider().as_str(),
            reason = inference.reason(),
            "provider を決めました"
        );
    }
}

fn require_series(key: &str, series: &str) -> Result<(), ErrorData> {
    require_key(key)?;
    if series.is_empty() {
        Err(invalid("series は必須です"))
    } else {
        Ok(())
    }
}

impl Server {
    /// 起動の本体（DES-004 §4.1）。[provider] を決め、その provider の DB を開き、
    /// [モデルの識別子] を照合（記録が無ければ記録）してから返す。どれかに失敗すれば起動を中止する。
    pub async fn start(config: config::Config) -> Result<Self> {
        let network::Selection {
            inference,
            fingerprint,
        } = network::select(&config).await?;
        crate::startup::report(
            "推論の動作テストが完了しました。DB とモデルの識別子を照合しています",
        );
        let server = Self::with_inference(config, inference)?;
        let identity = server.0.inference.identity();
        let recorded = server
            .0
            .store
            .run(move |db| store::verify_or_record_identity(db, &identity, &fingerprint))
            .await?;
        if recorded {
            tracing::info!("DB にモデルの識別子を記録しました（EMB-407）");
        }
        // M-16: 選んだ provider と理由は、識別子の照合（M-6）が通った後に出す。照合に失敗して中止する起動では出さない。
        log_selection(&server.0.inference);
        Ok(server)
    }

    /// 推論窓口が選んだ provider の DB を開く（DES-004 §5.2 M-18・M-19・§6.4。PDB-01・PDB-02・CFG-405）。
    /// DB の場所は provider と設定から導き（`Provider::db_path`）、次元数は推論窓口の埋め込み係の値を使う。
    /// 設定（`embedding.*`・`server.db_path`）は読み込み時の値のまま変えない。
    pub(crate) fn with_inference(config: config::Config, inference: Inference) -> Result<Self> {
        let fetcher = Fetcher::new(&config.fetcher)?;
        let db_path = inference.provider().db_path(&config);
        let store = Store::open(db_path, inference.dim())?;
        tracing::info!(
            provider = inference.provider().as_str(),
            db_path = %db_path,
            embedding_model = %inference.model(),
            embedding_dim = inference.dim(),
            retention_days = config.trash.retention_days,
            "サーバーを初期化しました"
        );
        let (shutdown, _) = watch::channel(false);
        Ok(Self(Arc::new(State {
            config,
            store,
            fetcher,
            inference,
            locks: Mutex::new(HashMap::new()),
            jobs: Mutex::new(Jobs::default()),
            job_capacity: Arc::new(Semaphore::new(MAX_RUNNING_SYNC_JOBS)),
            shutdown,
        })))
    }

    async fn key_lock(&self, key: &str) -> Result<OwnedMutexGuard<()>> {
        let lock = {
            let mut locks = self
                .0
                .locks
                .lock()
                .map_err(|_| anyhow::anyhow!("KEY ロックの取得に失敗しました"))?;
            locks.retain(|_, lock| lock.strong_count() > 0);
            if let Some(lock) = locks.get(key).and_then(Weak::upgrade) {
                lock
            } else {
                let lock = Arc::new(AsyncMutex::new(()));
                locks.insert(key.to_owned(), Arc::downgrade(&lock));
                lock
            }
        };
        Ok(lock.lock_owned().await)
    }

    async fn check_key(&self, key: &str, must_exist: bool) -> Result<(), ErrorData> {
        let owned = key.to_owned();
        let state = self
            .0
            .store
            .read(move |db| store::state(db, &owned))
            .await
            .map_err(internal)?;
        state_error(key, &state, must_exist).map_or(Ok(()), Err)
    }

    async fn mutation(&self, key: &str) -> Result<OwnedMutexGuard<()>, ErrorData> {
        self.check_key(key, false).await?;
        let guard = self.key_lock(key).await.map_err(internal)?;
        self.check_key(key, false).await?;
        Ok(guard)
    }

    async fn upsert_one(&self, key: &str, series: &str, doc: Document) -> Result<UpsertOutcome> {
        let file_id = doc.resolve_file_id()?;
        let source_count = [&doc.content, &doc.url, &doc.local_path]
            .iter()
            .filter(|value| !value.is_empty())
            .count();
        ensure!(
            source_count == 1,
            "content / url / local_path のいずれか 1 つを指定してください"
        );
        // EXT-03: URL からの取得は、設定で有効にしたときだけ行う（既定は無効）。無効なら、ネットワークに出ない。
        ensure!(
            doc.url.is_empty() || self.0.config.fetcher.enabled,
            "url からの取得は無効です。doc-db.yaml の fetcher.enabled を true にすると有効になります"
        );
        // SRC-01: local_path から登録する文書は、実ファイルの場所を保存し、本文を DB に持たない。
        let local = (!doc.local_path.is_empty()).then(|| doc.local_path.clone());
        let content = if !doc.url.is_empty() {
            self.0.fetcher.fetch(&doc.url).await.context("fetch")?
        } else if !doc.local_path.is_empty() {
            let local_path = doc.local_path.clone();
            tokio::task::spawn_blocking(move || network::read_local(Path::new(&local_path)))
                .await?
                .context("local_path")?
        } else {
            doc.content
        };
        let content = original::normalize(&content);
        // 現行と同じく、クライアントの hash に依存せず正規化後の本文から算出する。
        let hash = chunker::sha256_hex(&content);
        let (key, series) = (key.to_owned(), series.to_owned());
        let max_size = self.0.config.chunker.max_chunk_size;
        let (existing, content) = {
            let (key, series, file_id, hash, local) = (
                key.clone(),
                series.clone(),
                file_id.clone(),
                hash.clone(),
                local.clone(),
            );
            self.0
                .store
                .run(move |db| {
                    let document = store::Document {
                        key: &key,
                        series: &series,
                        file_id: &file_id,
                        hash: &hash,
                        local_path: local.as_deref(),
                        chunk_size: max_size,
                    };
                    Ok((store::reuse(db, &document, &content)?, content))
                })
                .await?
        };
        if matches!(existing, Reuse::Complete) {
            return Ok(UpsertOutcome::Skipped);
        }
        // SRC-07: Embedding が欠けた同一内容の record は、登録時と同じ大きさで分割して、欠けたチャンクだけを補う
        // （設定を変えた後でも、全チャンクを Embedding し直さない。DIF-02）。保存済みの大きさが無ければ、現在の設定。
        let split_size = match &existing {
            Reuse::Incomplete {
                chunk_size: Some(stored),
                ..
            } => *stored,
            _ => max_size,
        };
        let chunks =
            tokio::task::spawn_blocking(move || chunker::split(&content, split_size)).await??;
        // チャンクの分割が保存時と一致しない（内容が同じでも、分割規則が変わったときなど）ときは、全チャンクを登録し直す。
        if let Reuse::Incomplete {
            record_id,
            total,
            missing,
            ..
        } = existing
            && chunks.len() == total
            && missing.iter().all(|chunk| {
                chunks.get(chunk.index).is_some_and(|new| {
                    // 本文を DB に持たないチャンクは、ハッシュで比べる（SRC-03）。旧版のチャンクは本文で比べる。
                    new.heading_path == chunk.heading_path
                        && match &chunk.hash {
                            Some(hash) => *hash == chunker::sha256_hex(&new.text),
                            None => new.text == chunk.text,
                        }
                })
            })
        {
            let input: Vec<_> = missing
                .iter()
                .map(|chunk| chunks[chunk.index].embed_text.as_str())
                .collect();
            let embedded = self.embed_texts(&input).await;
            let error = embedded.failure(&file_id, |position| missing[position].index);
            let filled: Vec<_> = missing
                .iter()
                .zip(embedded.vectors)
                .filter_map(|(chunk, vector)| vector.map(|vector| (chunk.id, vector)))
                .collect();
            if !filled.is_empty() {
                self.0
                    .store
                    .run(move |db| store::fill_vectors(db, &key, record_id, filled))
                    .await?;
            }
            return Ok(UpsertOutcome::Processed(error));
        }
        let input: Vec<_> = chunks
            .iter()
            .map(|chunk| chunk.embed_text.as_str())
            .collect();
        let embedded = self.embed_texts(&input).await;
        let error = embedded.failure(&file_id, |position| position);
        let vectors = embedded.vectors;
        self.0
            .store
            .run(move |db| {
                let document = store::Document {
                    key: &key,
                    series: &series,
                    file_id: &file_id,
                    hash: &hash,
                    local_path: local.as_deref(),
                    chunk_size: split_size,
                };
                store::save(db, &document, chunks, vectors)
            })
            .await?;
        Ok(UpsertOutcome::Processed(error))
    }

    /// 推論窓口から文書の Embedding を得る。1 回の件数（provider ごと: openai は 100、local は
    /// `local.batch_size`）ずつの分割と、失敗した位置・原因の判定は窓口が行う（DES-004 M-12・M-17）。
    /// 失敗した位置は `None` で、原因は既存どおり `embed: ` で始まる文言にする（DES-001 §10.2）。
    async fn embed_texts(&self, input: &[&str]) -> Embedded {
        let network::DocumentEmbeddings {
            vectors,
            failed,
            error,
        } = self.0.inference.embed_documents(input).await;
        Embedded {
            vectors,
            failed,
            error: error
                .map(|error| format!("embed: {error}"))
                .unwrap_or_default(),
        }
    }

    async fn upsert_into(&self, key: &str, series: &str, doc: Document, result: &mut UpsertResult) {
        let file_id = doc.file_id_or_path();
        match self.upsert_one(key, series, doc).await {
            Ok(UpsertOutcome::Skipped) => result.skipped += 1,
            Ok(UpsertOutcome::Processed(error)) => {
                result.processed += 1;
                result.errors.extend(error);
            }
            Err(error) => {
                tracing::warn!(%error, "文書の登録に失敗しました");
                result.failed += 1;
                result.errors.push(DocumentError {
                    path: file_id.clone(),
                    file_id,
                    error: format!("{error:#}"),
                    code: error_code(&error),
                    skipped_chunks: Vec::new(),
                });
            }
        }
    }

    async fn upsert(&self, input: DocumentsInput) -> ToolResult {
        require_series(&input.key, &input.series)?;
        if input.documents.is_empty() {
            return Err(invalid("documents が空です"));
        }
        let _guard = self.mutation(&input.key).await?;
        let mut result = UpsertResult::default();
        for doc in input.documents {
            self.upsert_into(&input.key, &input.series, doc, &mut result)
                .await;
        }
        tracing::info!(
            key = %input.key,
            series = %input.series,
            processed = result.processed,
            skipped = result.skipped,
            failed = result.failed,
            "文書を登録しました"
        );
        to_value(result)
    }

    async fn sync(&self, input: DocumentsInput) -> ToolResult {
        require_series(&input.key, &input.series)?;
        self.check_key(&input.key, false).await?;
        let permit = self
            .0
            .job_capacity
            .clone()
            .try_acquire_owned()
            .map_err(|_| invalid("同期ジョブの実行上限に達しました。後で再試行してください"))?;
        let job_id = uuid::Uuid::new_v4().simple().to_string();
        self.0
            .jobs
            .lock()
            .map_err(|_| internal_text("ジョブ状態を取得できません"))?
            .states
            .insert(
                job_id.clone(),
                Job {
                    status: "running",
                    processed: 0,
                    skipped: 0,
                    failed: 0,
                    deleted_paths_marked: 0,
                    errors: Vec::new(),
                    document_errors: Vec::new(),
                    code: None,
                },
            );
        let server = self.clone();
        let id = job_id.clone();
        let (log_key, log_series) = (input.key.clone(), input.series.clone());
        let mut shutdown = self.0.shutdown.subscribe();
        tokio::spawn(async move {
            let _permit = permit;
            let result = tokio::select! {
                _ = shutdown.wait_for(|stopped| *stopped) => Err(anyhow::anyhow!("サーバー終了のため同期を中断しました")),
                result = server.run_sync(&id, input) => result,
            };
            if let Err(error) = &result {
                tracing::warn!(job_id = id, %error, "同期ジョブが失敗しました");
            }
            let mut summary = None;
            match server.0.jobs.lock() {
                Ok(mut jobs) => {
                    if let Some(job) = jobs.states.get_mut(&id) {
                        job.status = if result.is_ok() { "done" } else { "failed" };
                        if let Err(error) = result {
                            job.code = Some(error_code(&error));
                            job.errors.push(error.to_string());
                        }
                        summary = Some((job.status, job.processed, job.skipped, job.failed));
                    }
                    jobs.completed.push_back(id.clone());
                    if jobs.completed.len() > 100
                        && let Some(old) = jobs.completed.pop_front()
                    {
                        jobs.states.remove(&old);
                    }
                }
                Err(error) => tracing::error!(%error, "同期ジョブの結果を記録できません"),
            }
            if let Some((status, processed, skipped, failed)) = summary {
                tracing::info!(
                    job_id = %id,
                    key = %log_key,
                    series = %log_series,
                    status,
                    processed,
                    skipped,
                    failed,
                    "同期ジョブが終了しました"
                );
            }
        });
        Ok(json!({"job_id": job_id}))
    }

    async fn run_sync(&self, id: &str, input: DocumentsInput) -> Result<()> {
        let _guard = self.key_lock(&input.key).await?;
        self.check_key(&input.key, false).await.map_err(coded)?;
        let mut result = UpsertResult::default();
        let desired = input
            .documents
            .iter()
            .map(Document::file_id_or_path)
            .collect::<HashSet<_>>();
        let mut all_documents_succeeded = true;
        for doc in input.documents {
            self.upsert_into(&input.key, &input.series, doc, &mut result)
                .await;
            all_documents_succeeded &= result.errors.is_empty();
            self.update_job(id, |job| {
                job.processed = result.processed;
                job.skipped = result.skipped;
                job.failed = result.failed;
                for error in result.errors.drain(..) {
                    job.errors
                        .push(format!("file_id {:?}: {}", error.file_id, error.error));
                    job.document_errors.push(JobDocumentError {
                        path: error.file_id.clone(),
                        file_id: error.file_id,
                        code: error.code,
                        skipped_chunks: error.skipped_chunks,
                    });
                }
            })?;
        }
        let marked = self
            .0
            .store
            .run(move |db| {
                store::sync_file_ids(
                    db,
                    &input.key,
                    &input.series,
                    &desired,
                    all_documents_succeeded,
                )
            })
            .await?;
        self.update_job(id, |job| job.deleted_paths_marked = marked)
    }

    fn update_job(&self, id: &str, update: impl FnOnce(&mut Job)) -> Result<()> {
        let mut jobs = self
            .0
            .jobs
            .lock()
            .map_err(|_| anyhow::anyhow!("ジョブ状態を取得できません"))?;
        update(
            jobs.states
                .get_mut(id)
                .context("ジョブ状態が見つかりません")?,
        );
        Ok(())
    }

    async fn get_status(&self, input: JobInput) -> ToolResult {
        let jobs = self
            .0
            .jobs
            .lock()
            .map_err(|_| internal_text("ジョブ状態を取得できません"))?;
        to_value(
            jobs.states
                .get(&input.job_id)
                .ok_or_else(|| invalid("指定の job_id が見つかりません"))?,
        )
    }

    async fn query(&self, input: QueryInput) -> ToolResult {
        require_key(&input.key)?;
        if input.query.is_empty() {
            return Err(invalid("query は必須です"));
        }
        let mode = search::Mode::parse(&input.mode).map_err(|error| invalid(error.to_string()))?;
        let top = if input.top_n <= 0 {
            10
        } else {
            input.top_n as usize
        };
        // QRY-LCK-01: KEY ロックは取らない。同じ KEY の長い同期を待たず、
        // ゴミ箱の判定とチャンクの取得は、単一の読み取りで行う（設計 §5.3 / §5.7）。
        let key = input.key.clone();
        let series = input.series.clone();
        let read = self
            .0
            .store
            .read(move |db| store::query_chunks(db, &key, &series, mode.needs_embedding()))
            .await
            .map_err(internal)?;
        let chunks = match read {
            store::QueryChunks::Missing => {
                return Err(state_error(&input.key, &KeyState::Missing, true)
                    .unwrap_or_else(|| internal_text("KEY の状態を判定できません")));
            }
            store::QueryChunks::Trashed => {
                return Err(state_error(&input.key, &KeyState::Trashed, true)
                    .unwrap_or_else(|| internal_text("KEY の状態を判定できません")));
            }
            store::QueryChunks::Active(chunks) => chunks,
        };
        // SRC-01 / SRC-02: 実ファイルから登録した文書の本文は、検索のたびに実ファイルから復元する。
        let max_chunk_size = self.0.config.chunker.max_chunk_size;
        let (chunks, original_warnings) =
            tokio::task::spawn_blocking(move || original::hydrate(chunks, max_chunk_size))
                .await
                .map_err(|error| {
                    internal(anyhow::Error::from(error).context("本文の復元が中断されました"))
                })?;
        let key = input.key.clone();
        let touch_error = self
            .0
            .store
            .run(move |db| store::touch(db, &key))
            .await
            .err();
        let request = search::Query {
            text: input.query,
            mode,
            top,
            literals: input.literals,
            lexical_fallback: input.lexical_fallback,
        };
        let mut result = search::run(chunks, request, &self.0.config.bm25, &self.0.inference)
            .await
            .map_err(internal)?;
        result.warnings.splice(0..0, original_warnings);
        result.provider = Some(self.0.inference.provider().as_str());
        if let Some(error) = touch_error {
            tracing::warn!(%error, "最終アクセス時刻を更新できません");
            result.warnings.insert(
                0,
                "TouchKey failed: サーバーログを確認してください".to_owned(),
            );
        }
        // DES-004 §6.6: 切り替えの警告は、他の警告（TouchKey failed を含む）より前、
        // warnings の先頭に置く。そのため、先頭への挿入を最後に行う。
        if self.0.inference.switched() {
            // PRV-07: 切り替えた直後は、local の DB が空か古いことがある。
            let key = input.key.clone();
            let synced = self
                .0
                .store
                .read(move |db| store::last_synced_at(db, &key))
                .await;
            let synced = match synced {
                Ok(Some(time)) => time,
                Ok(None) => "never".to_owned(),
                Err(error) => {
                    tracing::warn!(%error, "KEY の最終の同期の時刻を読めません");
                    "unknown (サーバーログを確認してください)".to_owned()
                }
            };
            result.warnings.insert(
                0,
                format!(
                    "provider switched to local at startup ({}); last sync of key {}: {synced}",
                    self.0.inference.reason(),
                    input.key
                ),
            );
        }
        to_value(result)
    }

    async fn delete_documents(&self, input: DeleteInput) -> ToolResult {
        require_series(&input.key, &input.series)?;
        let file_ids = resolve_file_ids(&input.file_ids, &input.paths).map_err(invalid)?;
        let _guard = self.mutation(&input.key).await?;
        let (deleted, missing) = self
            .0
            .store
            .run(move |db| store::delete_file_ids(db, &input.key, &input.series, &file_ids))
            .await
            .map_err(internal)?;
        if missing.is_empty() {
            Ok(json!({"deleted": deleted}))
        } else {
            let warnings: Vec<_> = missing
                .iter()
                .map(|file_id| format!("file_id {file_id:?} は存在しないためスキップ"))
                .collect();
            Ok(json!({"deleted": deleted, "warnings": warnings}))
        }
    }

    async fn delete_series(&self, input: SeriesInput) -> ToolResult {
        require_series(&input.key, &input.series)?;
        let _guard = self.mutation(&input.key).await?;
        let (removed, updated) = self
            .0
            .store
            .run(move |db| store::delete_series(db, &input.key, &input.series))
            .await
            .map_err(internal)?;
        Ok(json!({"removed_records": removed, "updated_records": updated}))
    }

    async fn schedule(&self, input: SeriesInput) -> ToolResult {
        require_series(&input.key, &input.series)?;
        let _guard = self.mutation(&input.key).await?;
        let (key, series) = (input.key.clone(), input.series.clone());
        let already = self
            .0
            .store
            .run(move |db| store::schedule(db, &key, &series))
            .await
            .map_err(internal)?;
        Ok(json!({"key": input.key, "series": input.series, "already_scheduled": already}))
    }

    async fn list_indexes(&self, _: EmptyInput) -> ToolResult {
        let indexes = self.0.store.read(store::indexes).await.map_err(internal)?;
        Ok(json!({"indexes": indexes}))
    }

    async fn trash(&self, input: KeyInput) -> ToolResult {
        require_key(&input.key)?;
        let _guard = self.key_lock(&input.key).await.map_err(internal)?;
        let key = input.key.clone();
        let timestamp = store::now();
        let stored_timestamp = timestamp.clone();
        let changed = self
            .0
            .store
            .run(move |db| store::set_trash(db, &key, Some(&stored_timestamp)))
            .await
            .map_err(internal)?;
        if !changed {
            return Err(invalid("指定の KEY が存在しないか、すでにゴミ箱にあります"));
        }
        Ok(json!({"key": input.key, "trashed": true, "trashed_at": timestamp}))
    }

    async fn restore(&self, input: KeyInput) -> ToolResult {
        require_key(&input.key)?;
        let _guard = self.key_lock(&input.key).await.map_err(internal)?;
        let key = input.key.clone();
        let changed = self
            .0
            .store
            .run(move |db| store::set_trash(db, &key, None))
            .await
            .map_err(internal)?;
        if !changed {
            return Err(invalid("指定の KEY がゴミ箱にありません"));
        }
        Ok(json!({"key": input.key, "restored": true}))
    }

    async fn list_trashed(&self, _: EmptyInput) -> ToolResult {
        let entries = self
            .0
            .store
            .read(|db| store::trashed(db))
            .await
            .map_err(internal)?;
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let retention = i64::from(self.0.config.trash.retention_days) * 86_400;
        let indexes: Vec<_> = entries
            .into_iter()
            .map(|(key, timestamp)| {
                let remaining = match OffsetDateTime::parse(&timestamp, &Rfc3339) {
                    Ok(at) => (at.unix_timestamp() + retention - now).max(0),
                    Err(error) => {
                        tracing::warn!(%error, "ゴミ箱投入時刻が不正です");
                        0
                    }
                };
                json!({"key": key, "trashed_at": timestamp, "remaining_seconds": remaining})
            })
            .collect();
        Ok(json!({"indexes": indexes}))
    }

    /// 保持期間を過ぎたゴミ箱の KEY と、削除予約を回収する。実際に物理削除したものを返す（TRS-07）。
    /// 運用ログは、この戻り値を `SweepReport::log` で書き出す。
    pub async fn sweep(&self, include_trash: bool) -> SweepReport {
        let mut report = SweepReport::default();
        let cutoff = OffsetDateTime::now_utc().unix_timestamp()
            - i64::from(self.0.config.trash.retention_days) * 86_400;
        if include_trash {
            match self.0.store.read(|db| store::trashed(db)).await {
                Ok(entries) => {
                    for (key, at) in entries {
                        if !is_expired(&at, cutoff) {
                            continue;
                        }
                        match self.sweep_key(key, at).await {
                            Ok(Some(disposed)) => report.disposed_keys.push(disposed),
                            Ok(None) => {}
                            Err(error) => tracing::warn!(%error, "ゴミ箱の回収に失敗しました"),
                        }
                    }
                }
                Err(error) => tracing::warn!(%error, "ゴミ箱一覧を取得できません"),
            }
        }
        match self.0.store.read(|db| store::pending(db)).await {
            Ok(entries) => {
                for entry in entries {
                    if !is_expired(&entry.marked_at, cutoff) {
                        continue;
                    }
                    match self.sweep_entry(entry).await {
                        Ok(Some(reclaimed)) => report.reclaimed_reservations.push(reclaimed),
                        Ok(None) => {}
                        Err(error) => tracing::warn!(%error, "削除予約の回収に失敗しました"),
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "削除予約一覧を取得できません"),
        }
        report.log();
        report
    }

    /// 保持期間を過ぎたゴミ箱の KEY を物理削除する。削除したときは、対象 KEY と実行日時を返す（TRS-07）。
    async fn sweep_key(&self, key: String, at: String) -> Result<Option<DisposedKey>> {
        let _guard = self.key_lock(&key).await?;
        let target = key.clone();
        let trashed_at = at.clone();
        let deleted = self
            .0
            .store
            .run(move |db| store::delete_trashed(db, &target, &trashed_at))
            .await?;
        Ok(deleted.then(|| DisposedKey {
            key,
            trashed_at: at,
            executed_at: executed_at(),
        }))
    }

    /// 削除予約を回収する（どの series からも参照されない orphan record を物理削除する）。
    /// 回収したときは、対象 KEY・series・file_id と実行日時を返す（TRS-07）。
    async fn sweep_entry(&self, entry: store::Pending) -> Result<Option<ReclaimedReservation>> {
        let _guard = self.key_lock(&entry.key).await?;
        let (key, series, file_id) = (
            entry.key.clone(),
            entry.series.clone(),
            entry.file_id.clone(),
        );
        let swept = self
            .0
            .store
            .run(move |db| store::sweep_pending(db, entry))
            .await?;
        Ok(swept.then(|| ReclaimedReservation {
            key,
            series,
            file_id,
            executed_at: executed_at(),
        }))
    }

    /// テスト用: 起動後の設定。読み込み時の値のまま変わっていないことを確かめる（PDB-01・CFG-405）。
    #[cfg(test)]
    pub(crate) fn config(&self) -> &config::Config {
        &self.0.config
    }

    pub fn begin_shutdown(&self) {
        self.0.job_capacity.close();
        self.0.shutdown.send_replace(true);
    }

    pub async fn stop_managed_tei(&self) {
        self.0.inference.stop_managed_tei().await;
    }

    pub async fn stop_jobs(&self) {
        self.begin_shutdown();
        // 停止通知後に全ジョブが終了するまで待つ。
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while self.0.job_capacity.available_permits() < MAX_RUNNING_SYNC_JOBS
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        if self.0.job_capacity.available_permits() < MAX_RUNNING_SYNC_JOBS {
            tracing::warn!("同期ジョブの終了待機がタイムアウトしました");
        }
    }
}

/// 運用ログに残す、処理を実行した日時（RFC 3339、UTC）。
/// 最終処分したゴミ箱の KEY の記録（TRS-07）。
#[derive(Debug, PartialEq, Eq)]
pub struct DisposedKey {
    pub key: String,
    pub trashed_at: String,
    pub executed_at: String,
}

/// 回収した削除予約の記録（TRS-07）。
#[derive(Debug, PartialEq, Eq)]
pub struct ReclaimedReservation {
    pub key: String,
    pub series: String,
    pub file_id: String,
    pub executed_at: String,
}

/// `Server::sweep` が、実際に物理削除したものの記録（TRS-07）。
/// データを返す部分と、ログに書く部分（`log`）を分けてあるので、記録の内容は、ログを通さずに確かめられる。
#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    pub disposed_keys: Vec<DisposedKey>,
    pub reclaimed_reservations: Vec<ReclaimedReservation>,
}

impl SweepReport {
    /// 記録を、運用ログ（INFO）に書き出す。
    fn log(&self) {
        for disposed in &self.disposed_keys {
            tracing::info!(
                key = %disposed.key,
                trashed_at = %disposed.trashed_at,
                executed_at = %disposed.executed_at,
                "ゴミ箱の KEY を最終処分しました（物理削除）"
            );
        }
        for reclaimed in &self.reclaimed_reservations {
            tracing::info!(
                key = %reclaimed.key,
                series = %reclaimed.series,
                file_id = %reclaimed.file_id,
                executed_at = %reclaimed.executed_at,
                "削除予約を回収しました（orphan record を物理削除）"
            );
        }
    }
}

fn executed_at() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_else(|_| "unknown".to_owned())
}

fn is_expired(timestamp: &str, cutoff: i64) -> bool {
    match OffsetDateTime::parse(timestamp, &Rfc3339) {
        Ok(at) => at.unix_timestamp() <= cutoff,
        Err(error) => {
            tracing::warn!(%error, "回収対象の時刻が不正です");
            false
        }
    }
}

fn to_value(value: impl Serialize) -> ToolResult {
    serde_json::to_value(value).map_err(|error| internal(error.into()))
}

fn arguments<T: DeserializeOwned>(
    arguments: Option<serde_json::Map<String, Value>>,
) -> Result<T, ErrorData> {
    serde_json::from_value(Value::Object(arguments.unwrap_or_default()))
        .map_err(|error| invalid(error.to_string()))
}

fn tool<T: JsonSchema>(name: &'static str, description: &'static str) -> Tool {
    let mut schema = schemars::schema_for!(T);
    let schema = schema.ensure_object().clone();
    Tool::new(name, description, schema)
}

static TOOLS: LazyLock<Vec<Tool>> = LazyLock::new(|| {
    vec![
        tool::<DocumentsInput>(
            "upsert_documents",
            "Markdown 文書を追加・更新する。各文書は file_id（path でもよい）で識別する。content、url、local_path は排他。url は、設定 fetcher.enabled を true にしたときだけ使える（既定は無効）。同一ハッシュの文書は Embedding を再利用する。local_path の文書は、本文を DB に持たず、検索のたびに実ファイルから読む。",
        ),
        tool::<DeleteInput>(
            "delete_documents",
            "指定の file_id（path でもよい）を series から切り離す。どの series からも参照されなくなった対象レコードは物理削除する。",
        ),
        tool::<SeriesInput>(
            "delete_series",
            "KEY 内の全レコードから指定の series を取り除く。他の series から参照されない対象レコードは物理削除する。",
        ),
        tool::<QueryInput>(
            "query",
            "Embedding・BM25・全文一致で候補チャンクを検索する。origin_signals で各候補の検出経路を確認できる。全文一致は、質問から検出した特殊な語（ID・ファイル名・識別子）、引用符で囲まれた語句、literals の語を探す。rerank は候補を Rerank で並べ替える（provider が local ならローカル推論サーバーの cross-encoder、openai なら LLM）。",
        ),
        tool::<EmptyInput>("list_indexes", "利用可能なインデックスを列挙する"),
        tool::<KeyInput>(
            "trash_index",
            "インデックスをゴミ箱に移す。保持期間が過ぎると自動で最終処分する。",
        ),
        tool::<EmptyInput>("list_trashed_indexes", "ゴミ箱のインデックスを列挙する"),
        tool::<KeyInput>("restore_index", "ゴミ箱からインデックスを復活する"),
        tool::<DocumentsInput>(
            "sync_documents",
            "KEY と series に属する文書の完全な一覧を非同期で同期する。一覧にない file_id（path でもよい）はその series から切り離す。空一覧を指定すると全文書を切り離す。返された job_id で進捗を確認する。",
        ),
        tool::<JobInput>("get_sync_status", "同期ジョブの進捗を取得する"),
        tool::<SeriesInput>(
            "schedule_delete_series",
            "series の削除を予約する。保持期間後に物理削除し、同じ series を同期すると予約が解除される。",
        ),
    ]
});

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("doc-db", VERSION))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(TOOLS.clone()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        TOOLS.iter().find(|tool| tool.name == name).cloned()
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = request.arguments;
        let value = match request.name.as_ref() {
            "upsert_documents" => self.upsert(arguments(args)?).await,
            "delete_documents" => self.delete_documents(arguments(args)?).await,
            "delete_series" => self.delete_series(arguments(args)?).await,
            "query" => self.query(arguments(args)?).await,
            "list_indexes" => self.list_indexes(arguments(args)?).await,
            "trash_index" => self.trash(arguments(args)?).await,
            "list_trashed_indexes" => self.list_trashed(arguments(args)?).await,
            "restore_index" => self.restore(arguments(args)?).await,
            "sync_documents" => self.sync(arguments(args)?).await,
            "get_sync_status" => self.get_status(arguments(args)?).await,
            "schedule_delete_series" => self.schedule(arguments(args)?).await,
            _ => Err(invalid("指定のツールが見つかりません")),
        }?;
        Ok(CallToolResult::structured(value).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 期限の判定は「`<=`（保持期間以上経過）」（設計 §8.5、TRS-06）。境界の秒は、期限切れとして回収する。
    #[test]
    fn expiry_includes_the_boundary_second() {
        let at = "2026-01-01T00:00:00Z";
        let boundary = OffsetDateTime::parse(at, &Rfc3339)
            .unwrap()
            .unix_timestamp();
        assert!(
            is_expired(at, boundary),
            "ちょうど保持期間が経った秒は期限切れ"
        );
        assert!(is_expired(at, boundary + 1));
        assert!(
            !is_expired(at, boundary - 1),
            "保持期間内は期限切れではない"
        );
        assert!(
            !is_expired("not a time", boundary),
            "不正な時刻は回収しない"
        );
    }
}
