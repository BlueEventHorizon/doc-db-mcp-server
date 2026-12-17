mod chunker;
mod config;
mod network;
mod original;
mod provider_cli;
mod search;
mod server;
mod startup;
mod store;
mod tei;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use axum::Router;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use std::{
    fs::{self, OpenOptions},
    net::Ipv4Addr,
    os::unix::fs::OpenOptionsExt,
    path::Path,
    sync::Mutex,
    time::Duration,
};
use tokio::{
    net::TcpListener,
    signal::unix::{SignalKind, signal},
};
use tracing::Level;

const VERSION: &str = include_str!("../VERSION").trim_ascii();

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("doc-db: {error:#}");
        std::process::exit(1);
    }
}

const USAGE: &str = "使い方: doc-db [--version | -v | --show-config | --help | -h]\n引数なしで、MCP サーバーを起動する。\n推論方式の設定: doc-db provider --help";
const PROVIDER_USAGE: &str = "\
使い方:
  doc-db provider get
  doc-db provider set <openai|local|auto>

get は設定値を表示する（稼働中の実際の方式ではない）。
set は設定だけを更新する。反映には doc-db の再起動が必要。
  openai  OpenAI を使う。API キーが必要。
  local   ローカル推論を使う。既定では取得済みモデルから TEI を自動起動する。
          モデルの既定の保存先は ~/.doc-db/models。OpenAI の DB とは別の DB を開く。
  auto    起動時に OpenAI を試し、キーがないか失敗した場合は local を試す。

例: doc-db provider set local";

#[derive(Debug, PartialEq)]
enum Command {
    Serve,
    Version,
    ShowConfig,
    Help,
    ProviderHelp,
    ProviderGet,
    ProviderSet(config::Select),
}

/// コマンドラインの引数を解釈する。未知の引数・余分な引数は、無視せず、エラーにする
/// （`--show-confg` のような打ち間違いで、設定を表示せずにサーバーが起動するのを防ぐ）。
fn parse_arguments(arguments: &[String]) -> Result<Command> {
    match arguments {
        [] => Ok(Command::Serve),
        [argument] if argument == "--version" || argument == "-v" => Ok(Command::Version),
        [argument] if argument == "--show-config" => Ok(Command::ShowConfig),
        [argument] if argument == "--help" || argument == "-h" => Ok(Command::Help),
        [group] if group == "provider" => Ok(Command::ProviderHelp),
        [group, action] if group == "provider" && matches!(action.as_str(), "--help" | "-h") => {
            Ok(Command::ProviderHelp)
        }
        [group, action] if group == "provider" && action == "get" => Ok(Command::ProviderGet),
        [group, action, help]
            if group == "provider"
                && matches!(action.as_str(), "get" | "set")
                && matches!(help.as_str(), "--help" | "-h") =>
        {
            Ok(Command::ProviderHelp)
        }
        [group, action, value] if group == "provider" && action == "set" => {
            let select = match value.as_str() {
                "openai" => config::Select::Openai,
                "local" => config::Select::Local,
                "auto" => config::Select::Auto,
                _ => anyhow::bail!(
                    "推論方式は openai、local、auto のいずれかです。\n{PROVIDER_USAGE}"
                ),
            };
            Ok(Command::ProviderSet(select))
        }
        [group, ..] if group == "provider" => anyhow::bail!("{PROVIDER_USAGE}"),
        _ => anyhow::bail!("未知の引数です: {}\n{USAGE}", arguments.join(" ")),
    }
}

async fn run() -> Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    run_with(&arguments).await
}

/// 起動の本体。引数を受け取る形にして、テストから呼べるようにしてある（挙動は `run` と同じ）。
async fn run_with(arguments: &[String]) -> Result<()> {
    let command = parse_arguments(arguments)?;
    if command == Command::Version {
        println!("{VERSION}");
        return Ok(());
    }
    if command == Command::Help {
        println!("{USAGE}");
        return Ok(());
    }
    if command == Command::ProviderHelp {
        println!("{PROVIDER_USAGE}");
        return Ok(());
    }
    if let Command::ProviderSet(select) = command {
        provider_cli::set(select)?;
        println!(
            "provider.select: {}（反映には doc-db の再起動が必要）",
            select.as_str()
        );
        return Ok(());
    }
    let (path, cfg) = config::Config::load(command == Command::Serve)?;
    if command == Command::ProviderGet {
        println!("{}", cfg.provider.select.as_str());
        return Ok(());
    }
    if command == Command::ShowConfig {
        println!("version:         {VERSION}");
        println!("config_path:     {}", path.display());
        println!("log.path:        {}", cfg.log.path);
        println!("log.level:       {}", cfg.log.level);
        println!("server.db_path:  {}", cfg.server.db_path);
        println!("server.port:     {}", cfg.server.port);
        // INS-402: 動作テストも接続もしない。設定された決め方と、provider ごとの値を表示する。
        println!("provider.select: {}", cfg.provider.select.as_str());
        // scripts/doc_db_server.sh が、起動の待ち時間（動作テストの最長より長く）をこの値から決める。
        println!(
            "provider.probe_timeout_seconds: {}",
            cfg.provider.probe_timeout_seconds
        );
        println!(
            "openai.model:    {} ({} dim)",
            cfg.embedding.model, cfg.embedding.dim
        );
        println!("local.db_path:   {}", cfg.local.db_path);
        println!("local.models_dir: {}", cfg.local.models_dir.display());
        println!("local.manage_tei: {}", cfg.local.managed_tei());
        println!(
            "local.tei_startup_timeout_seconds: {}",
            cfg.local.tei_startup_timeout_seconds
        );
        println!("local.base_url:  {}", cfg.local.base_url);
        println!(
            "local.model:     {}@{} ({} dim)",
            cfg.local.model, cfg.local.revision, cfg.local.dim
        );
        println!(
            "local.rerank:    {} ({})",
            cfg.local.rerank_url(),
            cfg.local.rerank_model
        );
        return Ok(());
    }

    configure_logging(&cfg.log)?;
    startup::report("設定を読み込みました。推論方式を確認しています");
    let addr = (Ipv4Addr::LOCALHOST, cfg.server.port);
    let interval = Duration::from_secs(cfg.trash.interval_seconds);
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let server = tokio::select! {
        server = server::Server::start(cfg) => server?,
        _ = interrupt.recv() => return Ok(()),
        _ = terminate.recv() => return Ok(()),
    };
    startup::report("DB の照合が完了しました。起動時の回収処理を確認しています");
    server.sweep(false).await;
    // 待受は、provider の決定・動作テスト・DB を開く・モデルの識別子の照合（Server::start）が通り、
    // 期限切れの削除予約を回収した（GC-03）後に始める（APP-004 PRV-02・EMB-404・PRV-06、DES-004 §4.1・§5.2 M-16 の
    // 事前条件「M-6 が通った」）。照合に失敗して中止する起動では、ポートを一度も待受にしない。
    // local_path を持つサーバーを利用者のネットワークへ公開しない。
    startup::report("MCP の待受を開始しています");
    let listener = TcpListener::bind(addr)
        .await
        .context("MCP の待受を開始できません")?;

    let transport = StreamableHttpServerConfig::default()
        .enforce_origin_validation()
        .with_max_request_body_bytes(64 * 1024 * 1024);
    let cancellation = transport.cancellation_token.clone();
    let app = router(server.clone(), transport);

    let worker_server = server.clone();
    let worker_cancel = cancellation.clone();
    let worker = tokio::spawn(async move {
        let mut timer = tokio::time::interval(interval);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = worker_cancel.cancelled() => break,
                _ = timer.tick() => { worker_server.sweep(true).await; },
            }
        }
    });
    println!("doc-db v{VERSION} 起動 ({})", listener.local_addr()?);
    tracing::info!(version = VERSION, addr = %listener.local_addr()?, "MCP サーバーを起動しました");
    let signal_cancel = cancellation.clone();
    let stopping_server = server.clone();
    let result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = interrupt.recv() => {},
                _ = terminate.recv() => {},
            }
            signal_cancel.cancel();
            stopping_server.begin_shutdown();
        })
        .await;
    cancellation.cancel();
    worker.abort();
    if let Err(error) = worker.await
        && !error.is_cancelled()
    {
        tracing::warn!(%error, "回収ワーカーが異常終了しました");
    }
    server.stop_jobs().await;
    server.stop_managed_tei().await;
    tracing::info!("MCP サーバーを停止しました");
    result.context("MCP サーバーが終了しました")
}

fn router(server: server::Server, transport: StreamableHttpServerConfig) -> Router {
    let service: StreamableHttpService<server::Server, LocalSessionManager> =
        StreamableHttpService::new(move || Ok(server.clone()), Default::default(), transport);
    Router::new().route_service("/mcp", service)
}

fn configure_logging(cfg: &config::Log) -> Result<()> {
    let level = match cfg.level.as_str() {
        "debug" => Level::DEBUG,
        "warn" => Level::WARN,
        "error" => Level::ERROR,
        _ => Level::INFO,
    };
    let builder = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_max_level(level);
    match cfg.path.as_str() {
        "stdout" => builder.with_writer(std::io::stdout).try_init(),
        "stderr" => builder.with_writer(std::io::stderr).try_init(),
        path => {
            if let Some(parent) = Path::new(path)
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
            {
                fs::create_dir_all(parent).context("ログディレクトリを作成できません")?;
            }
            let file = OpenOptions::new()
                .append(true)
                .create(true)
                .mode(0o600)
                .open(path)
                .context("ログを開けません")?;
            builder.with_writer(Mutex::new(file)).try_init()
        }
    }
    .map_err(|error| anyhow::anyhow!("ログを初期化できません: {error}"))
}
