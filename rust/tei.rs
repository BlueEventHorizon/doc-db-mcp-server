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

fn model_setup_commands(root: &Path) -> String {
    let destination = format!("'{}'", root.to_string_lossy().replace('\'', "'\\''"));
    // コマンドは行頭からそのまま貼り付けられるよう、プロンプトや行番号を付けない。
    format!(
        r#"利用する方法を1つ選び、区切り線の間だけをコピーしてターミナルに貼り付けてください。

【Homebrew 版 ｜ Apple Silicon Mac】
────────────────────────────────────────
brew install text-embeddings-inference python &&
"$(brew --prefix)/bin/python3" \
  "$(brew --prefix doc-db)/share/doc-db/provision_models.py" \
  download {destination} &&
doc-db
────────────────────────────────────────

【ソース版】
TEI と Python 3 を用意し、リポジトリのルートで実行してください。
────────────────────────────────────────
python3 scripts/local/provision_models.py download {destination} &&
./doc-db
────────────────────────────────────────

どちらも Hugging Face からモデルを取得・照合し、成功後に doc-db が TEI を起動します。
設定ファイルの編集や TEI の手動起動は不要です。

【OpenAI を使う場合】
モデルの取得は不要です。先に API キーを環境変数に設定してください。
────────────────────────────────────────
doc-db provider set openai && doc-db
────────────────────────────────────────

「doc-db ... 起動」と表示されたら、MCP クライアントから接続できます。"#
    )
}

fn snapshot(root: &Path, model: &str, revision: &str, role: &str) -> Result<PathBuf> {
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
    if !path.join("config.json").is_file() || !path.join("model.safetensors").is_file() {
        let defaults = Local::default();
        let is_bundled = (model, revision) == (&*defaults.model, &*defaults.revision)
            || (model, revision) == (&*defaults.rerank_model, &*defaults.rerank_revision);
        let next_steps = if is_bundled {
            model_setup_commands(root)
        } else {
            "同梱の取得スクリプトは既定モデル専用です。\n\
             設定で指定したモデルと revision のファイルを下記の場所に配置してから、doc-db を起動し直してください。"
                .to_owned()
        };
        anyhow::bail!(
            "ローカルモデルがありません（{role}）。\n\n{next_steps}\n\n\
             【不足しているモデル】\n{role}: {model}\nrevision: {revision}\n必要なモデルの場所: {}",
            path.display()
        );
    }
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
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                anyhow::Error::new(error).context(
                    "TEI の実行ファイル text-embeddings-router が見つかりません。\n\
                     Homebrew 版では `brew install text-embeddings-inference` を実行してください。\n\
                     導入済みの場合は doc-db を起動する環境の PATH に Homebrew の bin を追加してください。\n\
                     LaunchAgent では plist の EnvironmentVariables.PATH を直し、停止してから登録し直してください。",
                )
            } else {
                anyhow::Error::new(error).context("TEI の実行ファイル text-embeddings-router を起動できません")
            }
        })
}

impl ManagedTei {
    pub async fn start(local: &Local) -> Result<Self> {
        let embedding = snapshot(
            &local.models_dir,
            &local.model,
            &local.revision,
            "Embedding",
        )?;
        let rerank = snapshot(
            &local.models_dir,
            &local.rerank_model,
            &local.rerank_revision,
            "Rerank",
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
            models_dir: std::env::temp_dir()
                .join(uuid::Uuid::new_v4().to_string())
                .join("doc-db's models"),
            ..Local::default()
        };
        let Err(error) = ManagedTei::start(&local).await else {
            panic!("モデルがないのに起動した");
        };
        let message = error.to_string();
        let parts: Vec<_> = message
            .split("\n────────────────────────────────────────\n")
            .collect();
        assert_eq!(parts.len(), 7);
        assert!(parts[0].contains("【Homebrew"));
        assert!(parts[1].starts_with("brew install text-embeddings-inference python &&\n"));
        assert!(parts[1].contains(
            "\"$(brew --prefix)/bin/python3\" \\\n  \"$(brew --prefix doc-db)/share/doc-db/provision_models.py\" \\\n  download "
        ));
        assert!(parts[1].ends_with("doc-db'\\''s models' &&\ndoc-db"));
        assert!(parts[2].contains("【ソース版】"));
        assert!(parts[3].starts_with("python3 scripts/local/provision_models.py download "));
        assert!(parts[3].ends_with("doc-db'\\''s models' &&\n./doc-db"));
        assert!(parts[4].contains("【OpenAI"));
        assert_eq!(parts[5], "doc-db provider set openai && doc-db");
        assert!(parts[6].contains(&local.model));
        assert!(parts[6].contains(&local.revision));
    }

    #[test]
    fn managed_tei_does_not_suggest_downloading_defaults_for_custom_models() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let defaults = Local::default();
        let message = snapshot(&root, &defaults.rerank_model, &"1".repeat(40), "Rerank")
            .unwrap_err()
            .to_string();
        assert!(message.contains("Rerank:"));
        assert!(message.contains("同梱の取得スクリプトは既定モデル専用"));
        assert!(!message.contains("provision_models.py download"));
    }
}
