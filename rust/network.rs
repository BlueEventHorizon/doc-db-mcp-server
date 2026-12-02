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
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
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

/// OpenAI API が成功以外の HTTP 状態を返した。
#[derive(Debug)]
pub struct ApiStatus(pub u16);

impl std::fmt::Display for ApiStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "OpenAI API が HTTP {} を返しました", self.0)
    }
}

impl std::error::Error for ApiStatus {}

/// 再試行を尽くしても OpenAI から Embedding を得られなかった。
/// 認証・通信・HTTP エラー・応答の不正を含む。MCP エラーの識別子 `EMBEDDING_FAILED` に対応する。
#[derive(Debug)]
pub struct EmbeddingFailed(anyhow::Error);

impl EmbeddingFailed {
    /// 原因に含まれる OpenAI API の HTTP 状態コード。
    pub fn http_status(&self) -> Option<u16> {
        self.0
            .chain()
            .find_map(|cause| cause.downcast_ref::<ApiStatus>())
            .map(|status| status.0)
    }
}

// 既存クライアントが読む `embed: ...` の文言を変えないため、原因の文言をそのまま表示する。
impl std::fmt::Display for EmbeddingFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for EmbeddingFailed {}

pub struct OpenAi {
    client: Client,
    base_url: Url,
    api_key: String,
    embed_model: String,
    embed_dim: usize,
    embed_timeout: Duration,
    rerank_model: String,
    rerank_timeout: Duration,
    rerank_factor: usize,
}

/// Rerank に渡す候補ごとの本文の最大文字数（日本語でも効くよう、語数ではなく文字数で切る）。
const RERANK_PREVIEW_CHARS: usize = 1000;

/// Rerank の結果。`scores` は候補の順に、点を得た候補は `Some`、得られなかった候補は `None`。
/// `dropped` は、点を得られなかった候補の識別子と、不正な識別子・点を返した行の識別子。
pub struct RerankOutcome {
    pub scores: Vec<Option<f64>>,
    pub dropped: Vec<String>,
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

/// API キーを、環境変数の参照（`lookup`）から決める（PRE-01）。
/// `OPENAI_API_DOCDB_KEY` を優先し、未設定または空のときだけ `OPENAI_API_KEY` を使う。
/// 環境変数の参照を引数にして、優先順位を、環境を変えずに確かめられるようにしてある。
pub fn select_api_key(lookup: impl Fn(&str) -> Option<String>) -> Result<String> {
    ["OPENAI_API_DOCDB_KEY", "OPENAI_API_KEY"]
        .into_iter()
        .filter_map(lookup)
        .find(|value| !value.is_empty())
        .context("OPENAI_API_DOCDB_KEY または OPENAI_API_KEY が必要です")
}

impl OpenAi {
    pub fn new(cfg: &config::Config) -> Result<Self> {
        let api_key = select_api_key(|name| std::env::var(name).ok())?;
        Self::connect(cfg, api_key, Url::parse("https://api.openai.com/v1/")?)
    }

    fn connect(cfg: &config::Config, api_key: String, base_url: Url) -> Result<Self> {
        let client = Client::builder()
            .https_only(base_url.scheme() == "https")
            .redirect(Policy::none())
            .build()?;
        Ok(Self {
            client,
            base_url,
            api_key,
            embed_model: cfg.embedding.model.clone(),
            embed_dim: cfg.embedding.dim,
            embed_timeout: Duration::from_secs(cfg.embedding.timeout_seconds),
            rerank_model: cfg.rerank.model.clone(),
            rerank_timeout: Duration::from_secs(cfg.rerank.timeout_seconds),
            rerank_factor: cfg.rerank.factor,
        })
    }

    /// Rerank に渡す候補数の倍率（`top_n × factor` 件。RR-03）。
    pub fn rerank_factor(&self) -> usize {
        self.rerank_factor
    }

    #[cfg(test)]
    pub fn mock(cfg: &config::Config, url: Url) -> Result<Self> {
        Self::connect(cfg, "test-credential".to_owned(), url)
    }

    async fn send(
        &self,
        endpoint: &'static str,
        payload: &Value,
        timeout: Duration,
    ) -> Result<Vec<u8>> {
        let response = self
            .client
            .post(self.base_url.join(endpoint)?)
            .bearer_auth(&self.api_key)
            .json(payload)
            .timeout(timeout)
            .send()
            .await?;
        if !response.status().is_success() {
            return Err(ApiStatus(response.status().as_u16()).into());
        }
        limited_body(response, API_RESPONSE_LIMIT).await
    }

    pub async fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
        let payload =
            json!({"model": self.embed_model, "input": texts, "encoding_format": "float"});
        let mut last_error = None;
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_secs(1 << (attempt - 1))).await;
            }
            match self.embed_once(&payload, texts.len()).await {
                Ok(vectors) => return Ok(vectors),
                Err(error) => last_error = Some(error),
            }
        }
        let error =
            last_error.unwrap_or_else(|| anyhow::anyhow!("Embedding API を呼び出せませんでした"));
        Err(EmbeddingFailed(error).into())
    }

    async fn embed_once(&self, payload: &Value, count: usize) -> Result<Vec<Vec<f32>>> {
        let body = self.send("embeddings", payload, self.embed_timeout).await?;
        let reply: Embeddings = serde_json::from_slice(&body)?;
        let mut ordered = vec![Vec::new(); count];
        for row in reply.data {
            ensure!(
                row.embedding.len() == self.embed_dim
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
            });
        }
        let candidates: Vec<_> = order
            .iter()
            .enumerate()
            .map(|(id, &index)| {
                let chunk = &chunks[index];
                let preview = format!("{}\n{}", chunk.heading_path, chunk.text);
                let preview = preview.trim();
                let preview: String = preview.chars().take(RERANK_PREVIEW_CHARS).collect();
                json!({"id": id.to_string(), "preview": preview})
            })
            .collect();
        let input = json!({"query": query, "candidates": candidates}).to_string();
        let payload = json!({
            "model": self.rerank_model,
            "response_format": {"type": "json_object"},
            "temperature": 0,
            "messages": [
                {"role": "system", "content": "You rerank candidates by relevance to the query. Return JSON: {\"ranking\":[{\"id\":\"...\",\"score\":0..1}, ...]} with all ids included exactly once."},
                {"role": "user", "content": input}
            ]
        });
        let body = self
            .send("chat/completions", &payload, self.rerank_timeout)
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
        let mut scores: Vec<Option<f64>> = vec![None; order.len()];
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
        for (id, score) in scores.iter().enumerate() {
            if score.is_none() {
                dropped.push(id.to_string());
            }
        }
        dropped.sort();
        dropped.dedup();
        Ok(RerankOutcome { scores, dropped })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
