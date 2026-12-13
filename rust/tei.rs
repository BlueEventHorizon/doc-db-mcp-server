use crate::config::Local;
use anyhow::{Context, Result, ensure};
use std::{
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::process::{Child, Command};

pub struct ManagedTei {
    children: [Child; 2],
    pub embedding_url: String,
    pub rerank_url: String,
}

fn snapshot(root: &Path, model: &str, revision: &str) -> Result<PathBuf> {
    let (owner, name) = model
        .split_once('/')
        .context("モデル名は owner/name 形式で指定してください")?;
    let valid = |part: &str| {
        !part.is_empty()
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    ensure!(valid(owner) && valid(name), "モデル名が不正です");
    ensure!(
        revision.len() == 40 && revision.bytes().all(|b| b.is_ascii_hexdigit()),
        "モデルの revision は40桁のコミット SHA を指定してください"
    );
    let path = root.join(format!("models--{owner}--{name}/snapshots/{revision}"));
    ensure!(
        path.join("config.json").is_file() && path.join("model.safetensors").is_file(),
        "ローカルモデルがありません: {}。provision_models.py download {} で準備してください",
        path.display(),
        root.display()
    );
    Ok(path)
}

fn spawn(model: &Path, port: u16) -> Result<Child> {
    Command::new("text-embeddings-router")
        .arg("--model-id").arg(model)
        .args(["--hostname", "127.0.0.1", "--port", &port.to_string()])
        .env("HF_HUB_OFFLINE", "1")
        .env_remove("OPENAI_API_KEY")
        .env_remove("OPENAI_API_DOCDB_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()
        .context("text-embeddings-router を起動できません。TEI をインストールし、doc-db の PATH に追加してください")
}

impl ManagedTei {
    pub async fn start(local: &Local) -> Result<Self> {
        let embedding = snapshot(&local.models_dir, &local.model, &local.revision)?;
        let rerank = snapshot(
            &local.models_dir,
            &local.rerank_model,
            &local.rerank_revision,
        )?;
        let listener_a = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let listener_b = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let a = listener_a.local_addr()?.port();
        let b = listener_b.local_addr()?.port();
        drop(listener_a);
        let embed = spawn(&embedding, a)?;
        drop(listener_b);
        let rank = spawn(&rerank, b)?;
        let mut tei = Self {
            children: [embed, rank],
            embedding_url: format!("http://127.0.0.1:{a}"),
            rerank_url: format!("http://127.0.0.1:{b}"),
        };
        tracing::info!(embedding = %tei.embedding_url, rerank = %tei.rerank_url, "ローカル TEI の起動を待ちます");
        crate::startup::report(
            "Embedding と Rerank を起動しました。モデルの読み込みを待っています",
        );
        let wait = Duration::from_secs(local.tei_startup_timeout_seconds);
        tokio::time::timeout(wait, tei.ready())
            .await
            .with_context(|| format!("TEI が {} 秒以内に応答しませんでした", wait.as_secs()))??;
        Ok(tei)
    }

    async fn ready(&mut self) -> Result<()> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()?;
        let a = format!("{}/health", self.embedding_url);
        let b = format!("{}/health", self.rerank_url);
        let mut embedding_reported = false;
        let mut rerank_reported = false;
        loop {
            self.check()?;
            let (embed, rerank) = tokio::join!(client.get(&a).send(), client.get(&b).send());
            let embedding_ready = embed.is_ok_and(|r| r.status().is_success());
            let rerank_ready = rerank.is_ok_and(|r| r.status().is_success());
            if embedding_ready && !embedding_reported {
                crate::startup::report("Embedding のモデルが応答しました");
                embedding_reported = true;
            }
            if rerank_ready && !rerank_reported {
                crate::startup::report("Rerank のモデルが応答しました");
                rerank_reported = true;
            }
            if embedding_ready && rerank_ready {
                self.check()?;
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    fn check(&mut self) -> Result<()> {
        for (role, child) in ["Embedding", "Rerank"].into_iter().zip(&mut self.children) {
            if let Some(status) = child.try_wait()? {
                anyhow::bail!("{role} の TEI が起動中に終了しました: {status}");
            }
        }
        Ok(())
    }

    pub async fn stop(mut self) {
        for child in &mut self.children {
            if let Err(error) = child.kill().await {
                tracing::warn!(%error, "TEI の終了を確認できませんでした");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn managed_tei_uses_docdb_home_and_keeps_external_endpoints_compatible() {
        let home = Path::new("/test-home");
        let yaml = include_str!("../doc-db.yaml.example");
        let local = Config::parse(yaml.as_bytes(), home).unwrap().local;
        assert_eq!(local.models_dir, home.join(".doc-db/models"));
        assert!(local.managed_tei());
        let yaml = yaml.replace("http://127.0.0.1:8080", "http://127.0.0.1:19501");
        let local = Config::parse(yaml.as_bytes(), home).unwrap().local;
        assert!(!local.managed_tei());
    }

    #[tokio::test]
    async fn managed_tei_reports_missing_models_before_starting_any_process() {
        let local = Local {
            models_dir: std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
            ..Local::default()
        };
        let Err(error) = ManagedTei::start(&local).await else {
            panic!("モデルがないのに起動した");
        };
        assert!(error.to_string().contains("provision_models.py download"));
    }
}
