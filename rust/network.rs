use anyhow::{Context, Result, bail, ensure};
use reqwest::{
    Client, Response, Url,
    dns::{Addrs, Name, Resolve, Resolving},
    redirect::Policy,
};
use rustix::fs::{Mode, OFlags, open, openat};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::File,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Component, Path},
    time::Duration,
};

use crate::{config, store};

const DOCUMENT_LIMIT: usize = 10 * 1024 * 1024;
/// url 取得で許可するリダイレクトの回数（DOC-02）。
const MAX_REDIRECTS: usize = 5;
const API_RESPONSE_LIMIT: usize = 32 * 1024 * 1024;

pub struct Fetcher {
    client: Client,
    allow_private: bool,
}

impl Fetcher {
    pub fn new(config: &config::Fetcher) -> Result<Self> {
        let allow_private = config.allow_private;
        let mut client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(config.timeout_seconds))
            .redirect(Policy::custom(move |attempt| {
                // previous() は最初の URL を含む。N 回目のリダイレクトの判定時は N 件ある（DOC-02: 最大 5 回）。
                if attempt.previous().len() > MAX_REDIRECTS {
                    attempt.error("リダイレクト上限を超えました")
                } else if let Err(error) = validate_target(attempt.url(), allow_private) {
                    attempt.error(error.to_string())
                } else {
                    attempt.follow()
                }
            }));
        if !allow_private {
            client = client.dns_resolver(PublicDns);
        }
        Ok(Self {
            client: client.build()?,
            allow_private,
        })
    }

    pub async fn fetch(&self, url: &str) -> Result<String> {
        let url = Url::parse(url).context("文書 URL が不正です")?;
        validate_target(&url, self.allow_private)?;
        let response = self
            .client
            .get(url)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        ensure!(
            response.status().is_success(),
            "文書取得に失敗しました (HTTP {})",
            response.status()
        );
        if let Some(content_type) = response.headers().get(reqwest::header::CONTENT_TYPE) {
            ensure!(
                content_type
                    .to_str()?
                    .to_ascii_lowercase()
                    .starts_with("text/"),
                "文書の Content-Type が text/ ではありません"
            );
        }
        let bytes = limited_body(response, DOCUMENT_LIMIT).await?;
        utf8_body(bytes)
    }
}

/// 本文は UTF-8 のみ。不正なバイトは、置換せず、失敗として返す（DOC-01）。
fn utf8_body(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes)
        .map_err(|error| anyhow::anyhow!("文書が UTF-8 ではありません（{error}）"))
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            // reqwest が接続に使うアドレス自体を検査し、同じ DNS 応答を返す。
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addresses.is_empty() || addresses.iter().any(|address| !is_public(address.ip())) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "文書 URL の接続先が公開 IP ではありません",
                )
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

pub(crate) fn validate_target(url: &Url, allow_private: bool) -> Result<()> {
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.username().is_empty()
            && url.password().is_none(),
        "文書 URL は認証情報を含まない HTTP(S) URL を指定してください"
    );
    let host = url.host_str().context("文書 URL にホストがありません")?;
    if !allow_private && let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        ensure!(is_public(ip), "文書 URL の接続先が公開 IP ではありません");
    }
    Ok(())
}

fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => public_ipv4(ip),
        IpAddr::V6(ip) => public_ipv6(ip),
    }
}

fn public_ipv4(ip: Ipv4Addr) -> bool {
    !matches!(
        ip.octets(),
        [0 | 10 | 127 | 224..=255, ..]
            | [100, 64..=127, ..]
            | [169, 254, ..]
            | [172, 16..=31, ..]
            | [192, 0, 0 | 2, _]
            | [192, 88, 99, _]
            | [192, 168, ..]
            | [198, 18 | 19, ..]
            | [198, 51, 100, _]
            | [203, 0, 113, _]
    )
}

fn public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return public_ipv4(mapped);
    }
    let [first, second, ..] = ip.segments();
    // グローバルユニキャストの中でも、トンネル・文書用・特殊用途を除く。
    (0x2000..=0x3fff).contains(&first)
        && !matches!(
            (first, second),
            (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3fff, _)
        )
}

async fn limited_body(mut response: Response, limit: usize) -> Result<Vec<u8>> {
    ensure!(
        response
            .content_length()
            .is_none_or(|length| length <= limit as u64),
        "HTTP 本文の上限を超えました"
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        ensure!(
            chunk.len() <= limit - bytes.len(),
            "HTTP 本文の上限を超えました"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// エラー応答の本文から読む上限（バイト）。
const ERROR_BODY_READ_LIMIT: usize = 4096;
/// ログに残すエラーの要点の上限（文字）。
const ERROR_DETAIL_CHARS: usize = 300;

/// 推論 API のエラー応答の本文から、原因の要点を取り出す。読めなければ空文字を返す（失敗を隠さないため、呼び出し側は状態コードを別に持つ）。
async fn error_detail(mut response: Response, api_key: Option<&str>) -> (String, Option<String>) {
    let mut bytes = Vec::new();
    while bytes.len() < ERROR_BODY_READ_LIMIT {
        match response.chunk().await {
            Ok(Some(chunk)) => bytes.extend_from_slice(&chunk),
            _ => break,
        }
    }
    bytes.truncate(ERROR_BODY_READ_LIMIT);
    summarize_error_body_parts(&bytes, api_key)
}

/// エラー本文の要点（OpenAI 形式なら `error.type`・`error.code`・`error.message`、それ以外は本文の先頭）。
/// API キーと、`sk-` で始まるキーらしい文字列は伏せる（OpenAI は、無効なキーの本文に、キーの一部を載せる）。
#[cfg(test)]
fn summarize_error_body(body: &[u8], api_key: Option<&str>) -> String {
    summarize_error_body_parts(body, api_key).0
}

/// ログ用の要点と、`warnings` に載せてよい原因を返す。原因は、JSON の `error.type`・`error.code`・
/// `error.message` を取り出せたときだけ `Some`（伏せ字と長さの制限は同じ）。本文の生の文字列は載せない（DES-001 §10.2）。
fn summarize_error_body_parts(body: &[u8], api_key: Option<&str>) -> (String, Option<String>) {
    let text = String::from_utf8_lossy(body);
    let structured = serde_json::from_str::<Value>(&text).ok().and_then(|value| {
        let error = value.get("error")?;
        let field = |name: &str| error.get(name).and_then(Value::as_str);
        let parts: Vec<String> = [("type", field("type")), ("code", field("code"))]
            .into_iter()
            .filter_map(|(name, value)| value.map(|value| format!("{name}={value}")))
            .chain(field("message").map(|message| format!("message={message}")))
            .collect();
        (!parts.is_empty()).then(|| parts.join(" "))
    });
    let log = redact_error_text(
        structured
            .clone()
            .unwrap_or_else(|| text.trim().to_string()),
        api_key,
    );
    (
        log,
        structured.map(|cause| redact_error_text(cause, api_key)),
    )
}

fn redact_error_text(summary: String, api_key: Option<&str>) -> String {
    let mut redacted = summary;
    if let Some(key) = api_key.filter(|key| !key.is_empty()) {
        redacted = redacted.replace(key, "***");
    }
    static KEY_LIKE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"sk-[A-Za-z0-9_*.\-]+").unwrap());
    let redacted = KEY_LIKE.replace_all(&redacted, "sk-***");
    redacted
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(ERROR_DETAIL_CHARS)
        .collect()
}

pub fn read_local(path: &Path) -> Result<String> {
    ensure!(
        path.is_absolute() && !path.components().any(|part| part == Component::ParentDir),
        "local_path は親参照を含まない絶対パスを指定してください"
    );
    let canonical = path.canonicalize().context("local_path を解決できません")?;
    let directories = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut directory = open("/", directories, Mode::empty())?;
    let mut components = canonical
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .peekable();
    // 解決済みパスの各階層をディレクトリ FD に対して開き、再解決時のすり替えを防ぐ。
    let file = loop {
        let name = components
            .next()
            .context("local_path がファイルを指定していません")?;
        if components.peek().is_none() {
            break File::from(openat(
                &directory,
                name,
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?);
        }
        directory = openat(&directory, name, directories, Mode::empty())?;
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.len() <= DOCUMENT_LIMIT as u64,
        "local_path は 10 MiB 以下の通常ファイルを指定してください"
    );
    let mut bytes = Vec::new();
    file.take(DOCUMENT_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= DOCUMENT_LIMIT,
        "local_path のサイズ上限を超えました"
    );
    utf8_body(bytes)
}

/// 推論 API（OpenAI またはローカル推論サーバー）が成功以外の HTTP 状態を返した。
/// `cause` は応答本文の要点（JSON の `error.*`。伏せ字済み）。表示（`Display`）には含めない。
#[derive(Debug)]
pub struct ApiStatus {
    pub status: u16,
    pub cause: Option<String>,
}

impl std::fmt::Display for ApiStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "推論 API が HTTP {} を返しました", self.status)
    }
}

impl std::error::Error for ApiStatus {}

/// 失敗の原因の連鎖に含まれる、推論 API の応答本文の要点。`warnings` に添える（取り出せなければ `None`）。
pub fn api_cause(error: &anyhow::Error) -> Option<&str> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<ApiStatus>())
        .and_then(|status| status.cause.as_deref())
}

/// 再試行を尽くしても、選んだ provider から Embedding を得られなかった（ERR-401）。
/// 認証・通信・HTTP エラー・応答の不正を含む。MCP エラーの識別子 `EMBEDDING_FAILED` に対応する。
#[derive(Debug)]
pub struct EmbeddingFailed(anyhow::Error);

impl EmbeddingFailed {
    /// 原因に含まれる推論 API の HTTP 状態コード。
    pub fn http_status(&self) -> Option<u16> {
        self.0
            .chain()
            .find_map(|cause| cause.downcast_ref::<ApiStatus>())
            .map(|status| status.status)
    }
}

// 既存クライアントが読む `embed: ...` の文言を変えないため、原因の文言をそのまま表示する。
impl std::fmt::Display for EmbeddingFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for EmbeddingFailed {}

/// Embedding と Rerank の供給元（GLS-001 provider）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provider {
    Openai,
    Local,
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Local => "local",
        }
    }

    /// この provider の DB の場所（DES-004 §5.2 M-19・§6.4。PDB-01・PDB-02）。
    /// `openai` は `server.db_path`、`local` は `local.db_path`（省略時の既定の名前は設定の読み込みで決まる）。
    /// 2 つが同じパスなら、設定の読み込みで起動を中止している（M-15）。設定の値は書き換えない。
    pub fn db_path(self, cfg: &config::Config) -> &str {
        match self {
            Self::Openai => &cfg.server.db_path,
            Self::Local => &cfg.local.db_path,
        }
    }
}

/// Embedding の用途。`local` は用途ごとの接頭辞を付ける（EMB-403）。
#[derive(Clone, Copy)]
enum Purpose {
    Query,
    Document,
}

/// 動作テストとモデルの指紋に使う決まった文（DES-004 §6.3）。変えると既存の DB の指紋と照合できなくなる。
pub const PROBE_TEXT: &str = "doc-db の動作テストと、モデルの指紋に使う決まった文です。";

/// 1 つの推論 API の接続先。API キーは持たない（送るかどうかは、呼び出す側の型が決める）。
struct Endpoint {
    client: Client,
    url: Url,
    timeout: Duration,
}

impl Endpoint {
    /// `api_key` が `Some` のときだけ `Authorization` を送る。
    async fn post(
        &self,
        payload: &Value,
        timeout: Duration,
        api_key: Option<&str>,
    ) -> Result<Vec<u8>> {
        let mut request = self
            .client
            .post(self.url.clone())
            .json(payload)
            .timeout(timeout);
        if let Some(key) = api_key {
            request = request.bearer_auth(key);
        }
        let response = request.send().await.map_err(reqwest::Error::without_url)?;
        if !response.status().is_success() {
            let status = response.status().as_u16();
            let path = self.url.path().to_string();
            // 状態コードだけでは、権限不足・キーの無効などを区別できない。本文の要点を、ログにだけ残す。
            // エラーの文言（`ApiStatus`）は、既存のクライアントが読むため変えない（DES-004 §6.8）。
            let (detail, cause) = error_detail(response, api_key).await;
            tracing::warn!(
                status,
                path,
                detail,
                "推論 API が成功以外の状態を返しました"
            );
            return Err(ApiStatus { status, cause }.into());
        }
        limited_body(response, API_RESPONSE_LIMIT).await
    }
}

/// [provider] `openai` の 1 回の要求で Embedding するチャンクの件数。設定では変えない（DES-004 §6.2）。
const OPENAI_BATCH_SIZE: usize = 100;

/// 埋め込み係（DES-004 §3・§6.2）。どちらも OpenAI 互換の `/v1/embeddings` に `{"model", "input"}` を送る。
enum Embedder {
    /// [provider] `openai`。API キーを `Authorization` で送る。接頭辞は付けず、1 回の件数は 100 で固定。
    OpenAi(OpenAiEmbedder),
    /// [provider] `local`（ローカル推論サーバー）。API キーを持たず、`Authorization` を送らない（M-3・SEC-403）。
    Local(LocalEmbedder),
}

struct OpenAiEmbedder {
    endpoint: Endpoint,
    api_key: String,
    model: String,
    dim: usize,
}

struct LocalEmbedder {
    endpoint: Endpoint,
    model: String,
    dim: usize,
    query_prefix: String,
    document_prefix: String,
    batch_size: usize,
}

impl Embedder {
    fn endpoint(&self) -> &Endpoint {
        match self {
            Self::OpenAi(embedder) => &embedder.endpoint,
            Self::Local(embedder) => &embedder.endpoint,
        }
    }

    /// `Authorization` で送る API キー。`Local` は持たない。
    fn api_key(&self) -> Option<&str> {
        match self {
            Self::OpenAi(embedder) => Some(&embedder.api_key),
            Self::Local(_) => None,
        }
    }

    fn model(&self) -> &str {
        match self {
            Self::OpenAi(embedder) => &embedder.model,
            Self::Local(embedder) => &embedder.model,
        }
    }

    fn dim(&self) -> usize {
        match self {
            Self::OpenAi(embedder) => embedder.dim,
            Self::Local(embedder) => embedder.dim,
        }
    }

    /// 用途の接頭辞（EMB-403）。`openai` は付けない（空）。
    fn prefix(&self, purpose: Purpose) -> &str {
        match (self, purpose) {
            (Self::OpenAi(_), _) => "",
            (Self::Local(embedder), Purpose::Query) => &embedder.query_prefix,
            (Self::Local(embedder), Purpose::Document) => &embedder.document_prefix,
        }
    }

    /// 記録する [モデルの識別子] の接頭辞の行（`openai` は空文字。DES-004 §6.4）。
    fn prefixes(&self) -> (&str, &str) {
        (self.prefix(Purpose::Query), self.prefix(Purpose::Document))
    }

    fn batch_size(&self) -> usize {
        match self {
            Self::OpenAi(_) => OPENAI_BATCH_SIZE,
            Self::Local(embedder) => embedder.batch_size,
        }
    }
}

enum Reranker {
    /// [provider] `openai` の LLM Rerank。
    Llm {
        endpoint: Endpoint,
        api_key: String,
        model: String,
    },
    /// ローカル推論サーバーの cross-encoder（RR-401）。
    CrossEncoder {
        endpoint: Endpoint,
        batch_size: usize,
    },
}

/// 推論の窓口（DES-004 §3）。登録・検索は、この窓口だけを使い、どの provider かを知らない。
pub struct Inference {
    provider: Provider,
    reason: String,
    switched: bool,
    embedder: Embedder,
    rerank: Reranker,
    rerank_fallback: Option<Reranker>,
    rerank_factor: usize,
    revision: String,
    managed_tei: std::sync::Mutex<Option<crate::tei::ManagedTei>>,
}

/// Rerank に渡す候補ごとの本文の最大文字数（日本語でも効くよう、語数ではなく文字数で切る）。
const RERANK_PREVIEW_CHARS: usize = 1000;

/// Rerank の結果。`scores` は候補の順に、点を得た候補は `Some`、得られなかった候補は `None`。
/// `dropped` は、点を得られなかった候補の識別子と、不正な識別子・点を返した行の識別子。
/// `warnings` は、予備の Rerank へ切り替えたこと（RR-405）。
pub struct RerankOutcome {
    pub scores: Vec<Option<f64>>,
    pub dropped: Vec<String>,
    pub warnings: Vec<String>,
}

/// 文書の Embedding の結果（DES-004 M-12）。`vectors` は入力と同じ長さ・同じ順で、失敗した位置は `None`。
/// `failed` は失敗した入力の位置（0 起点・昇順）。`error` は失敗の原因（`EmbeddingFailed`）で、
/// 複数の組が失敗したときは最後の組の原因だけを持つ（DES-001 §10 の表の現状のまま）。
pub struct DocumentEmbeddings {
    pub vectors: Vec<Option<Vec<f32>>>,
    pub failed: Vec<usize>,
    pub error: Option<anyhow::Error>,
}

#[derive(Deserialize)]
struct Embeddings {
    data: Vec<EmbeddingRow>,
}

#[derive(Deserialize)]
struct EmbeddingRow {
    index: usize,
    embedding: Vec<f32>,
}

#[derive(Deserialize)]
struct CrossScore {
    index: usize,
    score: f64,
}

/// API キーを、環境変数の参照（`lookup`）から決める（PRE-401）。
/// `OPENAI_API_DOCDB_KEY` を優先し、未設定または空のときだけ `OPENAI_API_KEY` を使う。
/// 環境変数の参照を引数にして、優先順位を、環境を変えずに確かめられるようにしてある。
pub fn select_api_key(lookup: impl Fn(&str) -> Option<String>) -> Result<String> {
    ["OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY"]
        .into_iter()
        .filter_map(lookup)
        .find(|value| !value.is_empty())
        .context("OPENAI_API_DOCDB_KEY または OPENAI_API_KEY が必要です")
}

fn openai_client(base_url: &Url) -> Result<Client> {
    Ok(Client::builder()
        .https_only(base_url.scheme() == "https")
        .redirect(Policy::none())
        .build()?)
}

/// ローカル推論サーバー用。プロキシを通さず（SEC-402）、名前は loopback に解決されるときだけ接続する（SEC-401）。
fn local_client() -> Result<Client> {
    Ok(Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .dns_resolver(LoopbackDns)
        .build()?)
}

struct LoopbackDns;

impl Resolve for LoopbackDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if !all_loopback(&addresses) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "ローカル推論サーバーの接続先が loopback ではありません",
                )
                .into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

/// SEC-401: 名前を解決した結果のアドレスが 1 つ以上あり、すべて loopback であるか（M-7）。
/// 起動時の検査（`check_loopback`）と接続時の解決（`LoopbackDns`）が同じ判定を使う。
pub(crate) fn all_loopback(addresses: &[SocketAddr]) -> bool {
    !addresses.is_empty() && addresses.iter().all(|address| address.ip().is_loopback())
}

/// SEC-401: 接続先のホストを解決し、すべてのアドレスが loopback であることを確かめる。
pub async fn check_loopback(url: &str) -> Result<()> {
    check_loopback_with(url, |host, port| async move {
        Ok(tokio::net::lookup_host((host.as_str(), port))
            .await?
            .collect())
    })
    .await
}

/// `check_loopback` の本体。名前の解決（`resolve`）を引数に取り、外部の DNS に頼らずに、
/// 解決した結果が loopback 以外のときに中止することを確かめられるようにしてある。
pub(crate) async fn check_loopback_with<F, Fut>(url: &str, resolve: F) -> Result<()>
where
    F: FnOnce(String, u16) -> Fut,
    Fut: std::future::Future<Output = io::Result<Vec<SocketAddr>>>,
{
    config::loopback_url_shape(url)?;
    let parsed = Url::parse(url)?;
    let host = parsed.host_str().context("ホストがありません")?;
    let host = host.trim_matches(['[', ']']);
    let port = parsed.port_or_known_default().unwrap_or(80);
    let addresses = resolve(host.to_owned(), port)
        .await
        .with_context(|| format!("接続先の名前を解決できません: {host}"))?;
    ensure!(
        all_loopback(&addresses),
        "ローカル推論サーバーの接続先は loopback に限ります（{host} は loopback 以外に解決されます）"
    );
    Ok(())
}

/// `openai` の経路で、起動時に接続先検査（M-7）に通す Rerank の接続先（DES-004 §4.1・§6.5・CFG-405）。
/// `local.rerank_base_url` を明示したとき（予備の cross-encoder を作るとき）だけ `Some` を返す。
/// 明示しなければ予備を作らないので、検査しない。
pub(crate) fn openai_rerank_check_target(cfg: &config::Config) -> Option<&str> {
    cfg.local.rerank_base_url.as_deref()
}

/// S1e（SEC-401・RR-405）: `openai` の動作テストに合格した後、予備の Rerank の接続先を検査する。
async fn check_openai_rerank_fallback(cfg: &config::Config) -> Result<()> {
    if let Some(url) = openai_rerank_check_target(cfg) {
        check_loopback(url).await.with_context(|| {
            format!(
                "local.rerank_base_url（{url}）が不正です（SEC-401）。ローカル推論サーバーの接続先は loopback に限ります"
            )
        })?;
    }
    Ok(())
}

fn join(base: &str, path: &str) -> Result<Url> {
    let mut base = Url::parse(base)?;
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    Ok(base.join(path)?)
}

fn cross_encoder(cfg: &config::Config) -> Result<Reranker> {
    cross_encoder_at(cfg, cfg.local.rerank_url())
}

fn cross_encoder_at(cfg: &config::Config, url: &str) -> Result<Reranker> {
    Ok(Reranker::CrossEncoder {
        endpoint: Endpoint {
            client: local_client()?,
            url: join(url, "rerank")?,
            timeout: Duration::from_secs(cfg.local.rerank_timeout_seconds),
        },
        batch_size: cfg.local.batch_size,
    })
}

impl Inference {
    /// [provider] `openai` の窓口。`local.rerank_base_url` を明示したときだけ、予備の Rerank を持つ（RR-405・CFG-405）。
    fn openai(
        cfg: &config::Config,
        api_key: String,
        base_url: Url,
        reason: String,
    ) -> Result<Self> {
        let client = openai_client(&base_url)?;
        let embed_timeout = Duration::from_secs(cfg.embedding.timeout_seconds);
        let rerank_timeout = Duration::from_secs(cfg.rerank.timeout_seconds);
        let rerank_fallback = match cfg.local.rerank_base_url {
            Some(_) => Some(cross_encoder(cfg)?),
            None => None,
        };
        Ok(Self {
            provider: Provider::Openai,
            reason,
            switched: false,
            embedder: Embedder::OpenAi(OpenAiEmbedder {
                endpoint: Endpoint {
                    client: client.clone(),
                    url: base_url.join("embeddings")?,
                    timeout: embed_timeout,
                },
                api_key: api_key.clone(),
                model: cfg.embedding.model.clone(),
                dim: cfg.embedding.dim,
            }),
            rerank: Reranker::Llm {
                endpoint: Endpoint {
                    client,
                    url: base_url.join("chat/completions")?,
                    timeout: rerank_timeout,
                },
                api_key,
                model: cfg.rerank.model.clone(),
            },
            rerank_fallback,
            rerank_factor: cfg.rerank.factor,
            revision: String::new(),
            managed_tei: std::sync::Mutex::new(None),
        })
    }

    /// [provider] `local` の窓口。
    fn local(
        cfg: &config::Config,
        reason: String,
        switched: bool,
        managed: Option<crate::tei::ManagedTei>,
    ) -> Result<Self> {
        let (embedding, rerank) = managed
            .as_ref()
            .map(|tei| (tei.embedding_url.as_str(), tei.rerank_url.as_str()))
            .unwrap_or((&cfg.local.base_url, cfg.local.rerank_url()));
        Ok(Self {
            provider: Provider::Local,
            reason,
            switched,
            embedder: Embedder::Local(LocalEmbedder {
                endpoint: Endpoint {
                    client: local_client()?,
                    url: join(embedding, "v1/embeddings")?,
                    timeout: Duration::from_secs(cfg.local.timeout_seconds),
                },
                model: cfg.local.model.clone(),
                dim: cfg.local.dim,
                query_prefix: cfg.local.query_prefix.clone(),
                document_prefix: cfg.local.document_prefix.clone(),
                batch_size: cfg.local.batch_size,
            }),
            rerank: cross_encoder_at(cfg, rerank)?,
            rerank_fallback: None,
            rerank_factor: cfg.rerank.factor,
            revision: cfg.local.revision.clone(),
            managed_tei: std::sync::Mutex::new(managed),
        })
    }

    #[cfg(test)]
    pub fn mock(cfg: &config::Config, url: Url) -> Result<Self> {
        Self::openai(
            cfg,
            "test-credential".to_owned(),
            url,
            "explicit".to_owned(),
        )
    }

    /// テスト用: ローカル推論サーバーの窓口を、任意の接続先（loopback の mock）へ向けて作る。
    #[cfg(test)]
    pub fn mock_local(cfg: &config::Config) -> Result<Self> {
        Self::local(cfg, "explicit".to_owned(), false, None)
    }

    pub async fn stop_managed_tei(&self) {
        let children = self
            .managed_tei
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(children) = children {
            children.stop().await;
        }
    }

    pub fn provider(&self) -> Provider {
        self.provider
    }

    /// 選んだ理由（`explicit` / `no_api_key` / `probe_passed` / `probe_failed: …`）。
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// `auto` で、OpenAI の動作テストに不合格のため `local` へ切り替えたか（PRV-07）。
    pub fn switched(&self) -> bool {
        self.switched
    }

    /// Rerank に渡す候補数の倍率（`top_n × factor` 件。RR-403）。
    pub fn rerank_factor(&self) -> usize {
        self.rerank_factor
    }

    /// 1 回の要求で Embedding するチャンクの件数（EMB-405）。
    pub fn batch_size(&self) -> usize {
        self.embedder.batch_size()
    }

    /// 選んだ provider の Embedding のモデル（`openai` は `embedding.model`、`local` は `local.model`）。
    pub fn model(&self) -> &str {
        self.embedder.model()
    }

    /// 選んだ provider の Embedding の次元数（`openai` は `embedding.dim`、`local` は `local.dim`）。
    /// DB を開くときの次元数の検査に使う（DES-004 §6.4・CFG-405）。
    pub fn dim(&self) -> usize {
        self.embedder.dim()
    }

    /// DB に記録する [モデルの識別子]（指紋を除く。EMB-404）。
    pub fn identity(&self) -> Vec<(&'static str, String)> {
        let (query_prefix, document_prefix) = self.embedder.prefixes();
        vec![
            ("provider", self.provider.as_str().to_owned()),
            ("model", self.embedder.model().to_owned()),
            ("revision", self.revision.clone()),
            ("dim", self.embedder.dim().to_string()),
            ("query_prefix", query_prefix.to_owned()),
            ("document_prefix", document_prefix.to_owned()),
        ]
    }

    /// 文書（チャンク）の Embedding（DES-004 M-12・M-17。EMB-405・PRV-05）。
    /// 1 回の件数（`batch_size`。0 なら 1）以下の組に分け、組を順に送る。組を順に並べると元の並びになる。
    /// 失敗した組は、その位置を `None` で埋めて `failed` に入れ、残りの組を続ける。provider は切り替えない。
    pub async fn embed_documents(&self, texts: &[&str]) -> DocumentEmbeddings {
        let mut embedded = DocumentEmbeddings {
            vectors: Vec::with_capacity(texts.len()),
            failed: Vec::new(),
            error: None,
        };
        for batch in texts.chunks(self.batch_size().max(1)) {
            let start = embedded.vectors.len();
            match self
                .embed_as(
                    Purpose::Document,
                    batch,
                    self.embedder.endpoint().timeout,
                    false,
                )
                .await
            {
                Ok(vectors) => embedded.vectors.extend(vectors.into_iter().map(Some)),
                Err(error) => {
                    tracing::warn!(
                        %error,
                        start,
                        count = batch.len(),
                        "Embedding に失敗したチャンクを本文のみで保存します"
                    );
                    embedded.failed.extend(start..start + batch.len());
                    embedded.vectors.resize_with(start + batch.len(), || None);
                    embedded.error = Some(error);
                }
            }
        }
        embedded
    }

    /// 検索の文の Embedding。
    pub async fn embed_query(&self, text: &str) -> Result<Vec<f32>> {
        let vectors = self
            .embed_as(
                Purpose::Query,
                &[text],
                self.embedder.endpoint().timeout,
                false,
            )
            .await?;
        vectors
            .into_iter()
            .next()
            .context("検索クエリの Embedding がありません")
    }

    /// 動作テスト（PRV-03）。決まった文を文書として Embedding し、指紋として返す。
    pub async fn probe(&self, timeout: Duration) -> Result<Vec<f32>> {
        let vectors = self
            .embed_as(Purpose::Document, &[PROBE_TEXT], timeout, true)
            .await?;
        vectors
            .into_iter()
            .next()
            .context("動作テストの Embedding がありません")
    }

    async fn embed_as(
        &self,
        purpose: Purpose,
        texts: &[&str],
        timeout: Duration,
        fingerprint_probe: bool,
    ) -> Result<Vec<Vec<f32>>> {
        let prefix = self.embedder.prefix(purpose);
        let input: Vec<String> = texts.iter().map(|text| format!("{prefix}{text}")).collect();
        let payload =
            json!({"model": self.embedder.model(), "input": input, "encoding_format": "float"});
        let mut last_error = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
            }
            match self.embed_once(&payload, texts.len(), timeout).await {
                Ok(vectors) if fingerprint_probe && vectors[0].iter().all(|v| *v == 0.0) => {
                    last_error = Some(anyhow::anyhow!(
                        "動作テストの Embedding がゼロベクトルのため指紋として照合できません"
                    ));
                }
                Ok(vectors) => return Ok(vectors),
                Err(error) => last_error = Some(error),
            }
        }
        let error =
            last_error.unwrap_or_else(|| anyhow::anyhow!("Embedding API を呼び出せませんでした"));
        Err(EmbeddingFailed(error).into())
    }

    async fn embed_once(
        &self,
        payload: &Value,
        count: usize,
        timeout: Duration,
    ) -> Result<Vec<Vec<f32>>> {
        let body = self
            .embedder
            .endpoint()
            .post(payload, timeout, self.embedder.api_key())
            .await?;
        let reply: Embeddings = serde_json::from_slice(&body)?;
        let mut ordered = vec![Vec::new(); count];
        for row in reply.data {
            ensure!(
                row.embedding.len() == self.embedder.dim()
                    && row.embedding.iter().all(|value| value.is_finite()),
                "Embedding の値または次元数が不正です"
            );
            let target = ordered
                .get_mut(row.index)
                .context("Embedding 応答の index が範囲外です")?;
            ensure!(
                target.is_empty(),
                "Embedding 応答に重複する index があります"
            );
            *target = row.embedding;
        }
        ensure!(
            ordered.iter().all(|vector| !vector.is_empty()),
            "Embedding 応答に欠落があります"
        );
        Ok(ordered)
    }

    /// Rerank（RR-401〜405）。主が失敗し、予備があれば予備で並べ、その旨を `warnings` に入れる。
    pub async fn rerank(
        &self,
        query: &str,
        chunks: &[store::Chunk],
        order: &[usize],
    ) -> Result<RerankOutcome> {
        if order.is_empty() {
            return Ok(RerankOutcome {
                scores: Vec::new(),
                dropped: Vec::new(),
                warnings: Vec::new(),
            });
        }
        let previews: Vec<String> = order
            .iter()
            .map(|&index| {
                let chunk = &chunks[index];
                let preview = format!("{}\n{}", chunk.heading_path, chunk.text);
                preview.trim().chars().take(RERANK_PREVIEW_CHARS).collect()
            })
            .collect();
        match rerank_with(&self.rerank, query, &previews).await {
            Ok(outcome) => Ok(outcome),
            Err(error) => {
                let Some(fallback) = &self.rerank_fallback else {
                    return Err(error);
                };
                tracing::warn!(%error, "Rerank に失敗したため、ローカル推論サーバーで Rerank します");
                let mut outcome =
                    rerank_with(fallback, query, &previews)
                        .await
                        .with_context(|| {
                            format!("予備の Rerank も失敗しました（主の失敗: {error:#}）")
                        })?;
                outcome
                    .warnings
                    .push(format!("rerank fell back to local: {error:#}"));
                Ok(outcome)
            }
        }
    }
}

async fn rerank_with(
    reranker: &Reranker,
    query: &str,
    previews: &[String],
) -> Result<RerankOutcome> {
    let (scores, mut dropped) = match reranker {
        Reranker::Llm {
            endpoint,
            api_key,
            model,
        } => rerank_llm(endpoint, api_key, model, query, previews).await?,
        Reranker::CrossEncoder {
            endpoint,
            batch_size,
        } => rerank_cross(endpoint, *batch_size, query, previews).await?,
    };
    for (id, score) in scores.iter().enumerate() {
        if score.is_none() {
            dropped.push(id.to_string());
        }
    }
    dropped.sort();
    dropped.dedup();
    Ok(RerankOutcome {
        scores,
        dropped,
        warnings: Vec::new(),
    })
}

type Scored = (Vec<Option<f64>>, Vec<String>);

async fn rerank_llm(
    endpoint: &Endpoint,
    api_key: &str,
    model: &str,
    query: &str,
    previews: &[String],
) -> Result<Scored> {
    let candidates: Vec<_> = previews
        .iter()
        .enumerate()
        .map(|(id, preview)| json!({"id": id.to_string(), "preview": preview}))
        .collect();
    let input = json!({"query": query, "candidates": candidates}).to_string();
    let payload = json!({
        "model": model,
        "response_format": {"type": "json_object"},
        // `temperature` は送らない（モデルの既定を使う）。`gpt-6-luna` は 0 を 400 で拒否するため。
        "messages": [
            {"role": "system", "content": "You rerank candidates by relevance to the query. Return JSON: {\"ranking\":[{\"id\":\"...\",\"score\":0..1}, ...]} with all ids included exactly once."},
            {"role": "user", "content": input}
        ]
    });
    let body = endpoint
        .post(&payload, endpoint.timeout, Some(api_key))
        .await?;
    let reply: Value = serde_json::from_slice(&body)?;
    let Some(content) = reply
        .pointer("/choices/0/message/content")
        .and_then(Value::as_str)
    else {
        bail!("Rerank の応答にメッセージがありません");
    };
    let result: Value = serde_json::from_str(content)?;
    let rows = result
        .get("ranking")
        .and_then(Value::as_array)
        .context("Rerank の応答に ranking がありません")?;
    let mut scores: Vec<Option<f64>> = vec![None; previews.len()];
    let mut dropped: Vec<String> = Vec::new();
    for row in rows {
        let raw_id = row["id"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| row["id"].to_string());
        let id = row["id"]
            .as_str()
            .and_then(|id| id.parse::<usize>().ok())
            .or_else(|| row["id"].as_u64().and_then(|id| usize::try_from(id).ok()));
        let score = row["score"]
            .as_f64()
            .filter(|score| (0.0..=1.0).contains(score));
        match (id.and_then(|id| scores.get_mut(id)), score) {
            (Some(target @ None), Some(score)) => *target = Some(score),
            _ => {
                tracing::warn!("Rerank が不正な候補識別子またはスコアを返しました");
                dropped.push(raw_id);
            }
        }
    }
    Ok((scores, dropped))
}

/// cross-encoder の Rerank。1 回の受付の上限（`batch_size`）ずつ送り、位置を元に戻して合わせる（RR-403・RR-404）。
async fn rerank_cross(
    endpoint: &Endpoint,
    batch_size: usize,
    query: &str,
    previews: &[String],
) -> Result<Scored> {
    let mut scores: Vec<Option<f64>> = vec![None; previews.len()];
    let mut dropped: Vec<String> = Vec::new();
    for (batch_number, batch) in previews.chunks(batch_size.max(1)).enumerate() {
        let offset = batch_number * batch_size.max(1);
        let payload =
            json!({"query": query, "texts": batch, "raw_scores": false, "truncate": true});
        let body = endpoint.post(&payload, endpoint.timeout, None).await?;
        let rows: Vec<CrossScore> =
            serde_json::from_slice(&body).context("Rerank の応答を解釈できません")?;
        for row in rows {
            let id = offset + row.index;
            let valid = row.index < batch.len()
                && row.score.is_finite()
                && (0.0..=1.0).contains(&row.score);
            match scores.get_mut(id) {
                Some(target @ None) if valid => *target = Some(row.score),
                _ => {
                    tracing::warn!("Rerank が不正な候補識別子またはスコアを返しました");
                    dropped.push(id.to_string());
                }
            }
        }
    }
    Ok((scores, dropped))
}

/// 起動時に決めた provider（DES-004 §6.3）。`fingerprint` は動作テストで得た指紋（EMB-406）。
pub struct Selection {
    pub inference: Inference,
    pub fingerprint: Vec<f32>,
}

/// [provider] を決める（PRV-01〜04）。明示した provider が使えなければ、切り替えずにエラーを返す。
pub async fn select(cfg: &config::Config) -> Result<Selection> {
    let api_key = select_api_key(|name| std::env::var(name).ok()).ok();
    select_with(cfg, api_key, Url::parse("https://api.openai.com/v1/")?).await
}

pub(crate) async fn select_with(
    cfg: &config::Config,
    api_key: Option<String>,
    openai_url: Url,
) -> Result<Selection> {
    let probe_timeout = Duration::from_secs(cfg.provider.probe_timeout_seconds);
    match (cfg.provider.select, api_key) {
        (config::Select::Openai, None) => bail!(
            "provider.select が openai ですが、OPENAI_API_DOCDB_KEY も OPENAI_API_KEY もありません。provider.select を local か auto にすると、ローカル推論サーバーで動きます"
        ),
        (config::Select::Openai, Some(key)) => {
            crate::startup::report("OpenAI の動作テスト中です");
            let inference = Inference::openai(cfg, key, openai_url, "explicit".to_owned())?;
            let fingerprint = inference.probe(probe_timeout).await.context(
                "OpenAI の動作テストに合格しません。provider.select を local か auto にすると、ローカル推論サーバーで動きます",
            )?;
            check_openai_rerank_fallback(cfg).await?;
            Ok(Selection {
                inference,
                fingerprint,
            })
        }
        (config::Select::Local, _) => select_local(cfg, "explicit".to_owned(), false).await,
        (config::Select::Auto, None) => select_local(cfg, "no_api_key".to_owned(), false).await,
        (config::Select::Auto, Some(key)) => {
            crate::startup::report("OpenAI の動作テスト中です");
            let inference = Inference::openai(cfg, key, openai_url, "probe_passed".to_owned())?;
            match inference.probe(probe_timeout).await {
                Ok(fingerprint) => {
                    check_openai_rerank_fallback(cfg).await?;
                    Ok(Selection {
                        inference,
                        fingerprint,
                    })
                }
                Err(error) => {
                    tracing::warn!(error = %format!("{error:#}"), "OpenAI の動作テストに合格しないため、local に切り替えます");
                    crate::startup::report(
                        "OpenAI の動作テストに失敗しました。ローカル推論に切り替えます",
                    );
                    // DES-004 §6.3: local も使えないときは、OpenAI の原因も並べて報告する。
                    select_local(cfg, format!("probe_failed: {error:#}"), true)
                        .await
                        .with_context(|| {
                            format!(
                                "OpenAI の動作テストに合格しないため local に切り替えましたが、local も使えません（OpenAI の原因: {error:#}）"
                            )
                        })
                }
            }
        }
    }
}

/// `local` を選ぶとき（明示・`auto` でキーなし・`auto` で OpenAI が不合格）は、Embedding と Rerank の
/// 両方の接続先を検査してから動作テストを行う（DES-004 §4.1）。
async fn select_local(cfg: &config::Config, reason: String, switched: bool) -> Result<Selection> {
    check_loopback(&cfg.local.base_url)
        .await
        .with_context(|| {
            format!(
                "local.base_url（{}）が不正です（SEC-401）。ローカル推論サーバーの接続先は loopback に限ります",
                cfg.local.base_url
            )
        })?;
    check_loopback(cfg.local.rerank_url())
        .await
        .with_context(|| {
            format!(
                "local.rerank_base_url（{}）が不正です（SEC-401）。ローカル推論サーバーの接続先は loopback に限ります",
                cfg.local.rerank_url()
            )
        })?;
    let managed = if cfg.local.managed_tei() {
        Some(crate::tei::ManagedTei::start(&cfg.local).await?)
    } else {
        None
    };
    let embedding_url = managed.as_ref().map_or_else(
        || cfg.local.base_url.clone(),
        |tei| tei.embedding_url.clone(),
    );
    let inference = Inference::local(cfg, reason, switched, managed)?;
    let timeout = Duration::from_secs(cfg.provider.probe_timeout_seconds);
    crate::startup::report("ローカル推論の動作テスト中です");
    let fingerprint = inference.probe(timeout).await.with_context(|| {
        let remedy = if cfg.local.managed_tei() {
            "doc-db が起動した TEI のログと local.models_dir を確認してください"
        } else {
            "外部管理のローカル推論サーバーを起動し、接続先を確認してください"
        };
        format!(
            "ローカル推論サーバー（{embedding_url}）に接続できないか、動作テストに合格しません。{remedy}"
        )
    })?;
    Ok(Selection {
        inference,
        fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 権限不足（制限付きキー）の本文から、原因（不足している権限）が読める。状態コードだけでは区別できない。
    #[test]
    fn error_body_summary_keeps_the_cause_of_openai_errors() {
        let body = br#"{"error":{"message":"You have insufficient permissions for this operation. Missing scopes: model.request.","type":"invalid_request_error","code":null}}"#;
        let summary = summarize_error_body(body, Some("dummy-key"));
        assert!(summary.contains("type=invalid_request_error"), "{summary}");
        assert!(
            summary.contains("Missing scopes: model.request."),
            "{summary}"
        );
    }

    /// キーそのものと、キーらしい文字列（`sk-…`）は、ログに残さない。
    #[test]
    fn error_body_summary_redacts_the_key() {
        let key = "secret-test-key-value";
        let body = format!(
            r#"{{"error":{{"message":"Incorrect API key provided: sk-proj-abc***xyz. Sent {key}.","type":"invalid_request_error","code":"invalid_api_key"}}}}"#
        );
        let summary = summarize_error_body(body.as_bytes(), Some(key));
        assert!(!summary.contains(key), "{summary}");
        assert!(!summary.contains("proj-abc"), "{summary}");
        assert!(summary.contains("code=invalid_api_key"), "{summary}");
    }

    /// 通しの確認: 401 を受けると、本文の要点が WARN ログに残る（キーは伏せる）。エラーの文言は変わらない（DES-004 §6.8）。
    #[tokio::test]
    async fn non_success_status_logs_the_body_summary_and_keeps_the_error_text() {
        use std::sync::{Arc, Mutex};

        #[derive(Clone)]
        struct Sink(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;
            fn make_writer(&'a self) -> Sink {
                self.clone()
            }
        }

        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(|| async {
                (
                    axum::http::StatusCode::UNAUTHORIZED,
                    r#"{"error":{"message":"You have insufficient permissions. Missing scopes: model.request. Key sk-proj-abc123***","type":"invalid_request_error","code":null}}"#,
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = Endpoint {
            client: Client::new(),
            url,
            timeout: Duration::from_secs(5),
        };

        let sink = Sink(Arc::default());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let error = {
            let _guard = tracing::subscriber::set_default(subscriber);
            endpoint
                .post(&json!({}), Duration::from_secs(5), Some("test-key"))
                .await
                .unwrap_err()
        };
        server.abort();

        assert_eq!(error.to_string(), "推論 API が HTTP 401 を返しました");
        // `warnings` に添える原因は、表示とは別に持つ。キーらしい文字列は伏せてある。
        let cause = api_cause(&error).expect("JSON の error.* を取り出せる");
        assert!(cause.contains("Missing scopes: model.request."), "{cause}");
        assert!(!cause.contains("proj-abc123"), "{cause}");
        let log = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(log.contains("WARN"), "{log}");
        assert!(log.contains("status=401"), "{log}");
        assert!(log.contains("/v1/chat/completions"), "{log}");
        assert!(log.contains("Missing scopes: model.request."), "{log}");
        assert!(!log.contains("proj-abc123"), "{log}");
    }

    /// LLM Rerank の要求。既定のモデルは `gpt-6-luna` で、`temperature` を送らない（0 を 400 で拒否するため）。
    #[tokio::test]
    async fn llm_rerank_request_uses_the_default_model_and_sends_no_temperature() {
        use std::sync::{Arc, Mutex};

        let seen: Arc<Mutex<Option<Value>>> = Arc::default();
        let sink = seen.clone();
        let app = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |body: axum::body::Bytes| {
                let sink = sink.clone();
                async move {
                    *sink.lock().unwrap() = serde_json::from_slice(&body).ok();
                    r#"{"choices":[{"message":{"content":"{\"ranking\":[{\"id\":\"0\",\"score\":0.9},{\"id\":\"1\",\"score\":0.1}]}"}}]}"#
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/v1/chat/completions",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let endpoint = Endpoint {
            client: Client::new(),
            url,
            timeout: Duration::from_secs(5),
        };

        let model = config::Rerank::default().model;
        assert_eq!(model, "gpt-6-luna");
        let (scores, dropped) = rerank_llm(
            &endpoint,
            "test-key",
            &model,
            "query",
            &["a".to_string(), "b".to_string()],
        )
        .await
        .unwrap();
        server.abort();

        assert_eq!(scores, vec![Some(0.9), Some(0.1)]);
        assert!(dropped.is_empty());
        let body = seen.lock().unwrap().clone().expect("要求を受けた");
        assert_eq!(body["model"], "gpt-6-luna");
        assert!(body.get("temperature").is_none(), "{body}");
        assert_eq!(body["response_format"]["type"], "json_object");
    }

    /// 本文の生の文字列は、ログにだけ残す。`warnings` に載せる原因は、JSON の `error.*` を取り出せたときだけ持つ。
    #[test]
    fn raw_body_text_is_never_offered_as_a_warning_cause() {
        for body in [
            &b"<html>bad gateway sk-proj-x</html>"[..],
            b"",
            b"{}",
            br#"{"error":{}}"#,
        ] {
            let (_, cause) = summarize_error_body_parts(body, None);
            assert_eq!(cause, None, "{}", String::from_utf8_lossy(body));
        }
        let (_, cause) = summarize_error_body_parts(
            br#"{"error":{"code":"invalid_api_key","message":"bad key dummy-key"}}"#,
            Some("dummy-key"),
        );
        assert_eq!(
            cause.as_deref(),
            Some("code=invalid_api_key message=bad key ***")
        );
        let error: anyhow::Error = ApiStatus {
            status: 502,
            cause: None,
        }
        .into();
        assert_eq!(api_cause(&error), None);
    }

    /// OpenAI 形式でない本文は先頭を使い、長さを制限する。空の本文は空文字になる。
    #[test]
    fn error_body_summary_falls_back_to_text_and_limits_length() {
        assert_eq!(
            summarize_error_body(b"  bad\ngateway  ", None),
            "bad gateway"
        );
        assert_eq!(summarize_error_body(b"", None), "");
        let long = "x".repeat(5000);
        assert_eq!(
            summarize_error_body(long.as_bytes(), None).chars().count(),
            ERROR_DETAIL_CHARS
        );
    }

    /// EXT-02 / DES §7.2: 公開 IP でないアドレスを、規則ごとの境界（内側の端と、すぐ外側の端）を含めて確かめる。
    /// 規則を 1 つ削る・範囲をずらすと、対応する行が失敗する。
    #[test]
    fn ssrf_table_non_public_ipv4_rules_and_their_boundaries() {
        // (アドレス, 公開か, 規則)
        let table: &[(&str, bool, &str)] = &[
            // 0.0.0.0/8
            ("0.0.0.0", false, "0/8 の先頭"),
            ("0.255.255.255", false, "0/8 の末尾"),
            ("1.0.0.0", true, "0/8 のすぐ外"),
            // 10.0.0.0/8（RFC1918）
            ("9.255.255.255", true, "10/8 のすぐ外（下）"),
            ("10.0.0.0", false, "10/8 の先頭"),
            ("10.255.255.255", false, "10/8 の末尾"),
            ("11.0.0.0", true, "10/8 のすぐ外（上）"),
            // 127.0.0.0/8（ループバック）
            ("126.255.255.255", true, "127/8 のすぐ外（下）"),
            ("127.0.0.1", false, "ループバック"),
            ("127.255.255.255", false, "127/8 の末尾"),
            ("128.0.0.0", true, "127/8 のすぐ外（上）"),
            // 100.64.0.0/10（共有アドレス空間）
            ("100.63.255.255", true, "100.64/10 のすぐ外（下）"),
            ("100.64.0.0", false, "100.64/10 の先頭"),
            ("100.127.255.255", false, "100.64/10 の末尾"),
            ("100.128.0.0", true, "100.64/10 のすぐ外（上）"),
            // 169.254.0.0/16（リンクローカル。クラウドのメタデータ）
            ("169.253.255.255", true, "169.254/16 のすぐ外（下）"),
            ("169.254.0.0", false, "169.254/16 の先頭"),
            ("169.254.169.254", false, "メタデータのアドレス"),
            ("169.254.255.255", false, "169.254/16 の末尾"),
            ("169.255.0.0", true, "169.254/16 のすぐ外（上）"),
            // 172.16.0.0/12（RFC1918）
            ("172.15.255.255", true, "172.16/12 のすぐ外（下）"),
            ("172.16.0.0", false, "172.16/12 の先頭"),
            ("172.31.255.255", false, "172.16/12 の末尾"),
            ("172.32.0.0", true, "172.16/12 のすぐ外（上）"),
            // 192.0.0.0/24・192.0.2.0/24（特殊用途・文書用）
            ("192.0.0.1", false, "192.0.0/24"),
            ("192.0.1.1", true, "192.0.0/24 と 192.0.2/24 の間"),
            ("192.0.2.1", false, "192.0.2/24（文書用）"),
            ("192.0.3.1", true, "192.0.2/24 のすぐ外"),
            // 192.88.99.0/24（6to4 リレー）
            ("192.88.98.1", true, "192.88.99/24 のすぐ外（下）"),
            ("192.88.99.1", false, "192.88.99/24"),
            ("192.88.100.1", true, "192.88.99/24 のすぐ外（上）"),
            // 192.168.0.0/16（RFC1918）
            ("192.167.255.255", true, "192.168/16 のすぐ外（下）"),
            ("192.168.0.0", false, "192.168/16 の先頭"),
            ("192.168.255.255", false, "192.168/16 の末尾"),
            ("192.169.0.0", true, "192.168/16 のすぐ外（上）"),
            // 198.18.0.0/15（ベンチマーク）
            ("198.17.255.255", true, "198.18/15 のすぐ外（下）"),
            ("198.18.0.0", false, "198.18/15 の先頭"),
            ("198.19.255.255", false, "198.18/15 の末尾"),
            ("198.20.0.0", true, "198.18/15 のすぐ外（上）"),
            // 198.51.100.0/24・203.0.113.0/24（文書用）
            ("198.51.99.1", true, "198.51.100/24 のすぐ外（下）"),
            ("198.51.100.1", false, "198.51.100/24（文書用）"),
            ("198.51.101.1", true, "198.51.100/24 のすぐ外（上）"),
            ("203.0.112.1", true, "203.0.113/24 のすぐ外（下）"),
            ("203.0.113.1", false, "203.0.113/24（文書用）"),
            ("203.0.114.1", true, "203.0.113/24 のすぐ外（上）"),
            // 224.0.0.0/4（マルチキャスト）と 240.0.0.0/4（予約済み）、ブロードキャスト
            ("223.255.255.255", true, "マルチキャストのすぐ外"),
            ("224.0.0.1", false, "マルチキャストの先頭"),
            ("239.255.255.255", false, "マルチキャストの末尾"),
            ("240.0.0.1", false, "予約済みの先頭"),
            ("255.255.255.255", false, "ブロードキャスト"),
            // 公開アドレス
            ("8.8.8.8", true, "公開"),
            ("1.1.1.1", true, "公開"),
        ];
        for (address, public, rule) in table {
            assert_eq!(
                is_public(address.parse().unwrap()),
                *public,
                "{address}（{rule}）は、公開={public} のはず"
            );
        }
    }

    /// EXT-02 / DES §7.2: IPv6 の判定（ユニークローカル・リンクローカル・ループバック・マルチキャスト・
    /// 文書用・トンネル、IPv4 射影アドレス）を、境界を含めて確かめる。
    #[test]
    fn ssrf_table_ipv6_rules_and_ipv4_mapped_addresses() {
        let table: &[(&str, bool, &str)] = &[
            ("::", false, "未指定"),
            ("::1", false, "ループバック"),
            ("fc00::1", false, "ユニークローカル fc00::/7 の先頭"),
            ("fdff:ffff::1", false, "ユニークローカル fc00::/7 の末尾"),
            ("fe80::1", false, "リンクローカル"),
            ("ff02::1", false, "マルチキャスト"),
            (
                "1fff::1",
                false,
                "グローバルユニキャストの範囲（2000::/3）のすぐ外（下）",
            ),
            (
                "4000::1",
                false,
                "グローバルユニキャストの範囲のすぐ外（上）",
            ),
            ("2000::1", true, "グローバルユニキャストの先頭"),
            ("3ffe::1", true, "グローバルユニキャストの範囲内"),
            ("2001::1", false, "2001:0::/23（Teredo・特殊用途）の先頭"),
            ("2001:1ff::1", false, "2001:0::/23 の末尾"),
            ("2001:200::1", true, "2001:0::/23 のすぐ外"),
            ("2001:db8::1", false, "文書用 2001:db8::/32"),
            ("2001:db9::1", true, "2001:db8::/32 のすぐ外"),
            ("2002::1", false, "6to4 2002::/16"),
            ("2003::1", true, "6to4 のすぐ外"),
            ("3fff::1", false, "文書用 3fff::/16"),
            ("2606:4700::1111", true, "公開（Cloudflare）"),
            ("2a00::1", true, "公開"),
            // IPv4 射影アドレスは、IPv4 の規則で判定する。
            ("::ffff:127.0.0.1", false, "射影: ループバック"),
            ("::ffff:10.0.0.1", false, "射影: 10/8"),
            ("::ffff:192.168.1.1", false, "射影: 192.168/16"),
            ("::ffff:169.254.169.254", false, "射影: メタデータ"),
            ("::ffff:8.8.8.8", true, "射影: 公開"),
        ];
        for (address, public, rule) in table {
            assert_eq!(
                is_public(address.parse().unwrap()),
                *public,
                "{address}（{rule}）は、公開={public} のはず"
            );
        }
    }

    /// EXT-02 / DES §7.2: URL の検査。HTTP(S) 以外、認証情報つき、公開でない IP の直書きを拒否する。
    /// `allow_private` は、IP の検査だけを緩める（スキームと認証情報の検査は、緩めない）。
    #[test]
    fn ssrf_table_url_validation() {
        let rejected = [
            "file:///tmp/test",
            "ftp://example.com/file.md",
            "gopher://example.com/",
            "data:text/plain,hello",
            "http://user:password@example.com/",
            "http://user@example.com/",
            "http://:password@example.com/",
            "http://127.0.0.1/",
            "http://0.0.0.0/",
            "http://10.0.0.1:8080/",
            "http://169.254.169.254/latest/meta-data/",
            "http://192.168.1.1/",
            "http://172.16.0.1/",
            "http://[::1]/",
            "http://[fe80::1]/",
            "http://[::ffff:10.0.0.1]/",
            "http://[fc00::1]/",
        ];
        for url in rejected {
            assert!(
                validate_target(&Url::parse(url).unwrap(), false).is_err(),
                "{url} は拒否されるはず"
            );
        }
        let accepted = [
            "http://8.8.8.8/",
            "https://example.com/doc.md",
            "https://[2606:4700::1111]/",
            // ホスト名は、ここでは解決しない（接続時に、解決した IP を検査する）。
            "http://localhost/",
        ];
        for url in accepted {
            assert!(
                validate_target(&Url::parse(url).unwrap(), false).is_ok(),
                "{url} は受理されるはず"
            );
        }
        // allow_private=true は、IP の検査だけを緩める。
        for url in ["http://127.0.0.1/", "http://[::1]/", "http://10.0.0.1/"] {
            assert!(
                validate_target(&Url::parse(url).unwrap(), true).is_ok(),
                "{url} は、allow_private=true なら受理されるはず"
            );
        }
        for url in [
            "file:///tmp/test",
            "ftp://example.com/",
            "http://user:password@127.0.0.1/",
        ] {
            assert!(
                validate_target(&Url::parse(url).unwrap(), true).is_err(),
                "{url} は、allow_private=true でも拒否されるはず"
            );
        }
    }
}
