use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    /// [provider] の決め方と動作テスト（APP-004 PRV-01〜03）。節ごと省略できる。
    #[serde(default)]
    pub provider: ProviderSection,
    /// [provider] `openai` の Embedding（CFG-403）。節ごと省略できる。
    #[serde(default)]
    pub embedding: Embedding,
    /// `model`・`timeout_seconds` は `openai` の値、`factor` は両 provider 共通（CFG-403・CFG-406）。
    #[serde(default)]
    pub rerank: Rerank,
    /// [provider] `local` の値（CFG-404）。節ごと省略できる。
    #[serde(default)]
    pub local: Local,
    pub chunker: Chunker,
    pub bm25: Bm25,
    pub fetcher: Fetcher,
    #[serde(default)]
    pub trash: Trash,
    #[serde(default)]
    pub log: Log,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub port: u16,
    pub db_path: String,
}

/// [provider] の決め方（GLS-001「provider の決め方」）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Select {
    Openai,
    Local,
    #[default]
    Auto,
}

impl Select {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Openai => "openai",
            Self::Local => "local",
            Self::Auto => "auto",
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderSection {
    pub select: Select,
    /// 動作テストの 1 回の制限時間（PRV-03。Embedding の制限時間とは別）。
    pub probe_timeout_seconds: u64,
}

impl Default for ProviderSection {
    fn default() -> Self {
        Self {
            select: Select::Auto,
            probe_timeout_seconds: 10,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Embedding {
    pub model: String,
    pub dim: usize,
    pub timeout_seconds: u64,
}

impl Default for Embedding {
    fn default() -> Self {
        Self {
            model: "text-embedding-3-large".into(),
            dim: 3072,
            timeout_seconds: 60,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Rerank {
    pub model: String,
    pub factor: usize,
    pub timeout_seconds: u64,
}

impl Default for Rerank {
    fn default() -> Self {
        Self {
            model: "gpt-4o-mini".into(),
            factor: 3,
            timeout_seconds: 30,
        }
    }
}

/// [provider] `local` の値（DES-004 §6.1）。
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Local {
    pub manage_tei: Option<bool>,
    pub models_dir: PathBuf,
    pub tei_startup_timeout_seconds: u64,
    pub base_url: String,
    pub model: String,
    pub revision: String,
    pub dim: usize,
    pub query_prefix: String,
    pub document_prefix: String,
    pub batch_size: usize,
    pub timeout_seconds: u64,
    /// 省略時は `DEFAULT_LOCAL_RERANK_URL`。`openai` の Rerank の予備（RR-405）は、明示したときだけ作る（CFG-405）。
    pub rerank_base_url: Option<String>,
    pub rerank_model: String,
    pub rerank_revision: String,
    pub rerank_timeout_seconds: u64,
    /// 省略時（空）は `server.db_path` の拡張子の前に `.local` を入れた名前（PDB-02・DES-004 §6.4）。
    pub db_path: String,
}

pub const DEFAULT_LOCAL_EMBED_URL: &str = "http://127.0.0.1:8080";
pub const DEFAULT_LOCAL_RERANK_URL: &str = "http://127.0.0.1:8081";

impl Default for Local {
    fn default() -> Self {
        Self {
            manage_tei: None,
            models_dir: PathBuf::new(),
            tei_startup_timeout_seconds: 600,
            base_url: DEFAULT_LOCAL_EMBED_URL.into(),
            model: "cl-nagoya/ruri-v3-310m".into(),
            revision: "18b60fb8c2b9df296fb4212bb7d23ef94e579cd3".into(),
            dim: 768,
            query_prefix: "検索クエリ: ".into(),
            document_prefix: "検索文書: ".into(),
            batch_size: 32,
            timeout_seconds: 60,
            rerank_base_url: None,
            rerank_model: "cl-nagoya/ruri-v3-reranker-310m".into(),
            rerank_revision: "bb46934ee9ed09f850b9fcff17501b3ef7ddb2b3".into(),
            rerank_timeout_seconds: 30,
            db_path: String::new(),
        }
    }
}

impl Local {
    pub fn managed_tei(&self) -> bool {
        self.manage_tei.unwrap_or_else(|| {
            self.base_url == DEFAULT_LOCAL_EMBED_URL && self.rerank_base_url.is_none()
        })
    }

    pub fn rerank_url(&self) -> &str {
        self.rerank_base_url
            .as_deref()
            .unwrap_or(DEFAULT_LOCAL_RERANK_URL)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Chunker {
    pub max_chunk_size: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bm25 {
    pub k1: f64,
    /// 文書長の正規化。0〜1。省略時は 0.75（0 は有効な値で、長さの正規化をしない）。
    #[serde(default = "default_bm25_b")]
    pub b: f64,
}

fn default_bm25_b() -> f64 {
    0.75
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fetcher {
    /// URL からの文書取得（`url` を指定した登録）を有効にするか（EXT-03）。省略時は無効。
    #[serde(default)]
    pub enabled: bool,
    pub timeout_seconds: u64,
    #[serde(default)]
    pub allow_private: bool,
}

/// ゴミ箱の自動最終処分（TRS-06）。節も各項目も省略でき、省略した項目は既定値になる。
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Trash {
    pub retention_days: u32,
    pub interval_seconds: u64,
}

impl Default for Trash {
    fn default() -> Self {
        Self {
            retention_days: 3,
            interval_seconds: 3600,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Log {
    pub path: String,
    pub level: String,
}

const DEFAULT_YAML: &[u8] = include_bytes!("../doc-db.yaml.example");

fn create_default_file(path: &Path) -> Result<bool> {
    let dir = path.parent().context("設定ディレクトリがありません")?;
    fs::create_dir_all(dir)?;
    let temp = dir.join(format!(".doc-db.yaml.{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        file.write_all(DEFAULT_YAML)?;
        file.sync_all()?;
        // 書き込み完了後に公開する。既存のパス（壊れた symlink を含む）は置き換えない。
        match fs::hard_link(&temp, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    })();
    fs::remove_file(&temp).context("既定設定の一時ファイルを削除できません")?;
    Ok(result?)
}

impl Config {
    pub fn load(create_if_missing: bool) -> Result<(PathBuf, Self)> {
        let home = std::env::home_dir().context("ホームディレクトリを解決できません")?;
        let path = home.join(".doc-db/doc-db.yaml");
        let missing = match fs::symlink_metadata(&path) {
            Ok(_) => false,
            Err(error) if error.kind() == ErrorKind::NotFound => true,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("設定を確認できません: {}", path.display()));
            }
        };
        if missing {
            let config =
                Self::parse(DEFAULT_YAML, &home).context("組み込みの既定設定が不正です")?;
            if !create_if_missing {
                return Ok((path, config));
            }
            if create_default_file(&path)
                .with_context(|| format!("既定設定を作成できません: {}", path.display()))?
            {
                eprintln!("既定設定を作成しました: {}", path.display());
                return Ok((path, config));
            }
            // 別のプロセスが先に作成した場合は、その設定を読み込む。
        }
        let yaml =
            fs::read(&path).with_context(|| format!("設定を読み込めません: {}", path.display()))?;
        let config = Self::parse(&yaml, &home)?;
        Ok((path, config))
    }

    pub(crate) fn parse(yaml: &[u8], home: &Path) -> Result<Self> {
        let input = std::str::from_utf8(yaml).context("設定ファイルが UTF-8 ではありません")?;
        let mut cfg: Self =
            serde_saphyr::from_str(input).context("設定ファイルの YAML が不正です")?;
        ensure!(
            cfg.server.port > 0 && !cfg.server.db_path.is_empty(),
            "server.port または server.db_path が不正です"
        );
        ensure!(
            !cfg.embedding.model.is_empty()
                && cfg.embedding.dim > 0
                && cfg.embedding.timeout_seconds > 0,
            "embedding の設定が不正です"
        );
        ensure!(
            !cfg.rerank.model.is_empty() && cfg.rerank.factor > 0 && cfg.rerank.timeout_seconds > 0,
            "rerank の設定が不正です"
        );
        ensure!(
            cfg.provider.probe_timeout_seconds > 0,
            "provider.probe_timeout_seconds が不正です"
        );
        ensure!(
            !cfg.local.model.is_empty()
                && cfg.local.dim > 0
                && cfg.local.batch_size > 0
                && cfg.local.timeout_seconds > 0
                && cfg.local.rerank_timeout_seconds > 0
                && (1..=3600).contains(&cfg.local.tei_startup_timeout_seconds),
            "local の設定が不正です"
        );
        if cfg.local.models_dir.as_os_str().is_empty() {
            cfg.local.models_dir = home.join(".doc-db/models");
        } else if let Ok(path) = cfg.local.models_dir.strip_prefix("~") {
            cfg.local.models_dir = home.join(path);
        }
        // SEC-401: 接続先の形式と、IP の literal なら loopback であることを、設定の読み込みで確かめる。
        // 名前は、接続の前に解決して確かめる（network::check_loopback）。
        for (name, url) in [
            ("local.base_url", cfg.local.base_url.as_str()),
            ("local.rerank_base_url", cfg.local.rerank_url()),
        ] {
            loopback_url_shape(url).with_context(|| format!("{name} が不正です"))?;
        }
        ensure!(
            cfg.chunker.max_chunk_size > 0,
            "chunker.max_chunk_size が不正です"
        );
        ensure!(
            cfg.bm25.k1.is_finite() && cfg.bm25.k1 > 0.0 && (0.0..=1.0).contains(&cfg.bm25.b),
            "bm25 の設定が不正です"
        );
        ensure!(
            cfg.fetcher.timeout_seconds > 0,
            "fetcher.timeout_seconds が不正です"
        );
        ensure!(
            cfg.trash.retention_days > 0 && cfg.trash.interval_seconds > 0,
            "trash の設定が不正です"
        );

        if cfg.log.path.is_empty() {
            cfg.log.path = "~/.doc-db/doc-db.log".into();
        }
        if cfg.log.level.is_empty() {
            cfg.log.level = "info".into();
        }
        ensure!(
            matches!(cfg.log.level.as_str(), "debug" | "info" | "warn" | "error"),
            "log.level が不正です"
        );
        cfg.server.db_path = expand_home(&cfg.server.db_path, home)?;
        cfg.log.path = expand_home(&cfg.log.path, home)?;
        cfg.local.db_path = if cfg.local.db_path.is_empty() {
            local_db_path(&cfg.server.db_path)
        } else {
            expand_home(&cfg.local.db_path, home)?
        };
        ensure!(
            !same_database_path(&cfg.local.db_path, &cfg.server.db_path),
            "local.db_path は server.db_path と別のファイルにしてください（PDB-01）"
        );
        Ok(cfg)
    }
}

fn same_database_path(left: &str, right: &str) -> bool {
    if left == right {
        return true;
    }
    let (left, right) = (Path::new(left), Path::new(right));
    if left == right {
        return true;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(a), Ok(b)) = (fs::metadata(left), fs::metadata(right))
            && (a.dev(), a.ino()) == (b.dev(), b.ino())
        {
            return true;
        }
    }
    fn resolve(path: &Path) -> Option<PathBuf> {
        fs::canonicalize(path).ok().or_else(|| {
            // 未作成の DB も、存在する親ディレクトリの別名を解決して比較する。
            let filename = path.file_name()?;
            let parent = path.parent()?;
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            fs::canonicalize(parent).ok().map(|dir| dir.join(filename))
        })
    }
    matches!((resolve(left), resolve(right)), (Some(a), Some(b)) if a == b)
}

/// `local` の DB の既定の場所。拡張子の前に `.local` を入れる（無ければ末尾に付ける）。
pub(crate) fn local_db_path(openai_path: &str) -> String {
    let path = Path::new(openai_path);
    match (path.file_stem(), path.extension()) {
        (Some(stem), Some(extension)) => path
            .with_file_name(format!(
                "{}.local.{}",
                stem.to_string_lossy(),
                extension.to_string_lossy()
            ))
            .to_string_lossy()
            .into_owned(),
        _ => format!("{openai_path}.local"),
    }
}

/// SEC-401: http の URL で、ホストが IP の literal なら loopback であること。名前はここでは解決しない。
pub(crate) fn loopback_url_shape(url: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url).context("URL として解釈できません")?;
    ensure!(
        parsed.scheme() == "http" && parsed.username().is_empty() && parsed.password().is_none(),
        "認証情報を含まない http の URL を指定してください"
    );
    let host = parsed.host_str().context("ホストがありません")?;
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>() {
        ensure!(
            ip.is_loopback(),
            "ローカル推論サーバーの接続先は loopback（127.0.0.1 / ::1）に限ります: {host}"
        );
    }
    Ok(())
}

fn expand_home(path: &str, home: &Path) -> Result<String> {
    let expanded = match path.strip_prefix("~/") {
        Some(relative) => home.join(relative.trim_start_matches('/')),
        None if path == "~" => home.to_path_buf(),
        None => return Ok(path.to_owned()),
    };
    expanded
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("設定パスが UTF-8 ではありません"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CFG-03: 未知のキーは、最上位にあっても、各節（server・embedding・rerank・chunker・bm25・fetcher・trash・log）
    /// の中にあっても、起動時にエラーになる。エラーは、そのキー名を示す（利用者が、打ち間違いに気づける）。
    /// 検出できる破り方: どれかの節の `deny_unknown_fields` を外す（その節の打ち間違いのキーが、黙って無視される）。
    #[test]
    fn example_loads_and_unknown_keys_are_rejected_naming_the_key_in_every_section() {
        let yaml = include_str!("../doc-db.yaml.example");
        let root = Path::new("/home/docdb");
        assert!(Config::parse(yaml.as_bytes(), root).is_ok());

        let error = Config::parse(format!("{yaml}\nzzz_unknown: true\n").as_bytes(), root)
            .err()
            .expect("最上位の未知のキーが受理された");
        assert!(format!("{error:#}").contains("zzz_unknown"), "{error:#}");

        for section in [
            "server",
            "embedding",
            "rerank",
            "chunker",
            "bm25",
            "fetcher",
            "trash",
            "log",
        ] {
            let header = format!("{section}:");
            let mut inserted = 0;
            let mutated = yaml
                .lines()
                .flat_map(|line| {
                    if line == header {
                        inserted += 1;
                        vec![line, "  zzz_unknown: 1"]
                    } else {
                        vec![line]
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(inserted, 1, "{section} の節が、設定の例に 1 つだけある");
            let error = Config::parse(mutated.as_bytes(), root)
                .err()
                .unwrap_or_else(|| panic!("{section} 節の未知のキーが受理された"));
            assert!(
                format!("{error:#}").contains("zzz_unknown"),
                "{section}: エラーがキー名を示さない: {error:#}"
            );
        }
    }
}
