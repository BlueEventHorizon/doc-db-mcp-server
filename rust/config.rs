use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    fs,
    path::{Path, PathBuf},
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub embedding: Embedding,
    pub rerank: Rerank,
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Embedding {
    pub model: String,
    pub dim: usize,
    pub timeout_seconds: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rerank {
    pub model: String,
    pub factor: usize,
    pub timeout_seconds: u64,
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

impl Config {
    pub fn load() -> Result<(PathBuf, Self)> {
        let home = std::env::home_dir().context("ホームディレクトリを解決できません")?;
        let path = home.join(".doc-db/doc-db.yaml");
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
        Ok(cfg)
    }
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
