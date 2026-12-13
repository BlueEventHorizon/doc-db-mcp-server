//! 曖昧だった要件（テスト一覧の「判断待ち」）を、確定した内容で固定するテスト。
//!
//! 各テストの doc コメントに、確定した要件 ID（または設計の節）を書く。
//! 確定した内容は、APP-001 と DES-001 に書いてある。

use super::spec::{Env, doc};
use super::*;
use crate::{
    config::Fetcher as FetcherConfig,
    network::{self, Fetcher},
};
use axum::{body::Body, http::StatusCode, response::Response as HttpResponse, routing::get};

// ---- DEL-02: series 単位の存在判定 ----

/// DEL-02: `delete_documents` は、指定した series に無い path を、存在しない path として扱う。
/// その path が、別の series にだけ存在していても同じで、スキップして警告に含める。
/// 別の series に残る record は、消えない。
#[tokio::test]
async fn delete_documents_treats_a_path_missing_from_the_series_as_missing() {
    let mut env = Env::new().await;
    env.upsert("test", "main", json!([doc("a.md", "a body")]))
        .await;
    env.upsert("test", "feat", json!([doc("b.md", "b body")]))
        .await;

    // main には b.md が無い（b.md は feat にだけある）。
    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md","b.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 1, "{result}");
    let warnings = result["warnings"].as_array().expect("警告がない").clone();
    assert_eq!(warnings.len(), 1, "{result}");
    assert!(warnings[0].as_str().unwrap().contains("b.md"), "{result}");
    assert_eq!(env.series_of("b body"), ["feat"], "feat の b.md は残る");
    assert_eq!(env.records_with("a body"), 0, "main だけの a.md は消える");

    // もう一度同じ指定をすると、a.md も存在しない path になる。
    let result = env
        .mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md"]}),
        )
        .await;
    assert_eq!(result["deleted"], 0, "{result}");
    assert!(
        result["warnings"][0].as_str().unwrap().contains("a.md"),
        "{result}"
    );
    env.finish().await;
}

// ---- DOC-04: Content-Type ヘッダの無い応答 ----

/// DOC-04: url 取得で、`Content-Type` ヘッダの無い応答は、text として受け入れる。
/// `text/` 以外の `Content-Type` は拒否する（拒否は spec.rs のテストが確かめている）。
#[tokio::test]
async fn fetch_accepts_a_response_without_content_type() {
    let app = Router::new().route(
        "/bare",
        get(|| async {
            HttpResponse::builder()
                .status(StatusCode::OK)
                .body(Body::from("# T\nbare body"))
                .unwrap()
        }),
    );
    let (url, task) = bind(app).await;
    let fetcher = Fetcher::new(&FetcherConfig {
        enabled: true,
        timeout_seconds: 5,
        allow_private: true,
    })
    .unwrap();
    let body = fetcher
        .fetch(url.join("bare").unwrap().as_str())
        .await
        .expect("Content-Type が無くても受け入れる");
    assert_eq!(body, "# T\nbare body");
    task.abort();
}

// ---- DOC-05: 1 行の長さの上限 ----

/// DOC-05: 1 行が 64 KiB（65,536 **バイト**）以上の文書は、その文書だけを失敗として `errors` に報告する。
/// 65,535 バイトの行は受け入れる。ほかの文書の登録は、続ける。
/// 上限は、文字数でなく、バイト数で判定する。「あ」は 3 バイトなので、
/// 21,845 文字（65,535 バイト）は受理し、21,846 文字（65,538 バイト）と、
/// 21,845 文字 + ASCII 1 文字（ちょうど 65,536 バイト）は失敗する。
/// 検出できる破り方: 文字数で数える（21,846 文字を受理してしまう）／`<` を `<=` にする（65,536 バイトを受理してしまう）。
#[tokio::test]
async fn a_line_of_64_kib_or_more_fails_only_that_document() {
    let mut env = Env::new().await;
    let limit = 64 * 1024;
    let ascii_at_limit = "a".repeat(limit - 1);
    let ascii_over = "a".repeat(limit);
    let multibyte_at_limit = "あ".repeat(21_845); // 65,535 バイト
    let multibyte_over = "あ".repeat(21_846); // 65,538 バイト（文字数は上限よりずっと少ない）
    let mixed_exact = format!("{}a", "あ".repeat(21_845)); // ちょうど 65,536 バイト
    assert_eq!(multibyte_at_limit.len(), limit - 1);
    assert_eq!(mixed_exact.len(), limit);
    assert!(multibyte_over.chars().count() < limit);
    let result = env
        .upsert(
            "test",
            "main",
            json!([
                doc("first.md", "first body"),
                {"path":"edge.md","content":format!("# T\n{ascii_at_limit}")},
                {"path":"edge-mb.md","content":format!("# T\n{multibyte_at_limit}")},
                {"path":"long.md","content":format!("# T\n{ascii_over}")},
                {"path":"long-mb.md","content":format!("# T\n{multibyte_over}")},
                {"path":"exact-mixed.md","content":format!("# T\n{mixed_exact}")},
                doc("after.md", "after body"),
            ]),
        )
        .await;
    // 受理: first・edge・edge-mb・after。失敗: long・long-mb・exact-mixed。
    assert_eq!(result["processed"], 4, "{result}");
    assert_eq!(result["failed"], 3, "{result}");
    let errors = result["errors"].to_string();
    for failed in ["long.md", "long-mb.md", "exact-mixed.md"] {
        assert!(
            errors.contains(failed),
            "{failed} が errors に無い: {result}"
        );
        assert_eq!(
            env.count(&format!(
                "SELECT COUNT(*) FROM records WHERE file_id='{failed}'"
            )),
            0,
            "{failed} は登録されない"
        );
    }
    for accepted in ["edge.md", "edge-mb.md"] {
        assert_eq!(
            env.count(&format!(
                "SELECT COUNT(*) FROM records WHERE file_id='{accepted}'"
            )),
            1,
            "{accepted} は登録される"
        );
    }
    assert_eq!(
        env.records_with("after body"),
        1,
        "失敗の後の文書も登録される"
    );
    env.finish().await;
}

// ---- DOC-06: local_path とシンボリックリンク ----

#[cfg(unix)]
mod symlink {
    use super::*;
    use std::os::unix::fs::symlink;

    fn absolute(workspace: &Workspace) -> PathBuf {
        fs::canonicalize(&workspace.0).unwrap()
    }

    /// DOC-06: シンボリックリンクは拒否せず、解決先を読む。解決後のパスにも、通常ファイルのみ・10 MiB 以下の
    /// 検査を行う。リンクが途中のディレクトリにあっても、同じ。
    #[test]
    fn local_path_follows_symlinks_and_checks_the_resolved_target() {
        let workspace = Workspace::new();
        let root = absolute(&workspace);
        fs::write(root.join("real.md"), "# T\nreal body").unwrap();
        fs::create_dir(root.join("dir")).unwrap();
        fs::write(root.join("dir/inner.md"), "inner body").unwrap();

        // 通常ファイルへのリンクは、解決先を読む。
        symlink(root.join("real.md"), root.join("link.md")).unwrap();
        assert_eq!(
            network::read_local(&root.join("link.md")).unwrap(),
            "# T\nreal body"
        );
        // 途中のディレクトリがリンクでも、解決先を読む。
        symlink(root.join("dir"), root.join("dirlink")).unwrap();
        assert_eq!(
            network::read_local(&root.join("dirlink/inner.md")).unwrap(),
            "inner body"
        );

        // ディレクトリへのリンクは、通常ファイルではないので失敗する。
        assert!(network::read_local(&root.join("dirlink")).is_err());
        // 存在しない先へのリンクは失敗する。
        symlink(root.join("ghost.md"), root.join("dangling.md")).unwrap();
        assert!(network::read_local(&root.join("dangling.md")).is_err());

        // 上限ちょうど（10 MiB）は読める。1 バイト超えると、リンクを経由しても失敗する。
        let limit = 10 * 1024 * 1024;
        fs::write(root.join("exact.md"), vec![b'a'; limit]).unwrap();
        fs::write(root.join("over.md"), vec![b'a'; limit + 1]).unwrap();
        symlink(root.join("exact.md"), root.join("exact-link.md")).unwrap();
        symlink(root.join("over.md"), root.join("over-link.md")).unwrap();
        assert_eq!(
            network::read_local(&root.join("exact-link.md"))
                .unwrap()
                .len(),
            limit
        );
        assert!(network::read_local(&root.join("over-link.md")).is_err());
    }

    /// DOC-06: `..` を含むパスと、相対パスは、リンクとは関係なく拒否する。
    /// 相対パスが指す先に、実ファイルが**実在する**ことを前提にする（実在しないから失敗した、という偶然を除く）。
    /// カレントディレクトリ（テストの実行時は、クレートのルート）の `Cargo.toml` を、相対パスで指す。
    /// 同じファイルを絶対パスで指せば読めるので、拒否の理由は、相対パスであることだけである。
    /// 検出できる破り方: 相対パスを受け付ける／`..` を許す。
    #[test]
    fn local_path_rejects_parent_references_and_relative_paths() {
        let workspace = Workspace::new();
        let root = absolute(&workspace);
        fs::write(root.join("real.md"), "body").unwrap();
        fs::create_dir(root.join("sub")).unwrap();

        // `..` を含む絶対パス。実ファイルに解決される（`sub/../real.md` = `real.md`）。
        assert!(root.join("real.md").is_file());
        assert!(network::read_local(&root.join("sub/../real.md")).is_err());
        assert!(network::read_local(&root.join("real.md")).is_ok());

        // 相対パス。指す先（カレントの Cargo.toml）は、実在する通常ファイル。
        let relative = Path::new("Cargo.toml");
        assert!(
            relative.is_file(),
            "前提: カレントディレクトリに Cargo.toml がある"
        );
        let error = network::read_local(relative).expect_err("相対パスが受理された");
        assert!(format!("{error:#}").contains("絶対パス"), "{error:#}");
        let absolute_path = fs::canonicalize(relative).unwrap();
        assert!(
            network::read_local(&absolute_path).is_ok(),
            "同じファイルを絶対パスで指せば読める（拒否の理由は、相対パスであること）"
        );
    }
}

// ---- CFG-03: 設定の必須キー ----

fn parse(yaml: &str) -> anyhow::Result<Config> {
    Config::parse(yaml.as_bytes(), Path::new("/home/docdb"))
}

/// 節 `section:` の下の、インデントされた行のうち、`key:` で始まる 1 行を取り除く。
/// 取り除く行が見つからなければ失敗する（テストが何も確かめないまま通ることを防ぐ）。
fn without_key(yaml: &str, section: &str, key: &str) -> String {
    let mut inside = false;
    let mut removed = 0;
    let mut kept = Vec::new();
    for line in yaml.lines() {
        let indented = line.starts_with(' ');
        if !indented && !line.trim().is_empty() && !line.starts_with('#') {
            inside = line.starts_with(&format!("{section}:"));
        }
        if inside && indented && line.trim_start().starts_with(&format!("{key}:")) {
            removed += 1;
            continue;
        }
        kept.push(line);
    }
    assert_eq!(removed, 1, "{section}.{key} の行が 1 つではない");
    kept.join("\n")
}

/// CFG-03 / APP-004 CFG-403: 設定の項目は、省略できるものを除いて必須で、欠けると起動を中止する（fail-fast）。
/// 既存の節の項目のうち省略できるのは、`log`・`trash`（節ごと、および各項目）・`bm25.b`・`fetcher.enabled`・
/// `fetcher.allow_private`、`embedding` と `rerank` の各項目（openai の値と共通の factor。CFG-403・CFG-406）だけ。
/// このほか、APP-004 CFG-404 の `provider`・`local` の節も省略できる。
/// APP-004 CFG-401: それ以外の既存の項目の必須は CFG-03 のとおり（欠けると起動を中止する）。
/// APP-004 CFG-403・CFG-406: `embedding` と `rerank` の項目を省略すると、同梱の設定サンプルと同じ値になる
/// （旧 CFG-03 の「embedding・rerank の各項目は必須」を置き換える）。
#[test]
fn only_the_documented_config_keys_may_be_omitted() {
    let yaml = include_str!("../../doc-db.yaml.example");
    assert!(parse(yaml).is_ok());
    let full = parse(yaml).unwrap();
    // CFG-403・CFG-406: 1 項目ずつ省略し、省略した項目が同梱の設定サンプルと同じ値になることを確かめる。
    type Pick = fn(&Config) -> String;
    let openai_values: [(&str, &str, Pick); 6] = [
        ("embedding", "model", |cfg| cfg.embedding.model.clone()),
        ("embedding", "dim", |cfg| cfg.embedding.dim.to_string()),
        ("embedding", "timeout_seconds", |cfg| {
            cfg.embedding.timeout_seconds.to_string()
        }),
        ("rerank", "model", |cfg| cfg.rerank.model.clone()),
        ("rerank", "factor", |cfg| cfg.rerank.factor.to_string()),
        ("rerank", "timeout_seconds", |cfg| {
            cfg.rerank.timeout_seconds.to_string()
        }),
    ];
    for (section, key, pick) in openai_values {
        let omitted = parse(&without_key(yaml, section, key))
            .unwrap_or_else(|error| panic!("{section}.{key} は省略できる（CFG-403）: {error:#}"));
        assert_eq!(
            pick(&omitted),
            pick(&full),
            "{section}.{key} を省略した値が、同梱の設定サンプルと違う（CFG-403・CFG-406）"
        );
    }
    for (section, key) in [
        ("server", "port"),
        ("server", "db_path"),
        ("chunker", "max_chunk_size"),
        ("bm25", "k1"),
        ("fetcher", "timeout_seconds"),
    ] {
        assert!(
            parse(&without_key(yaml, section, key)).is_err(),
            "{section}.{key} は必須（欠けたら起動を中止する）"
        );
    }
    for (section, key) in [
        ("bm25", "b"),
        ("fetcher", "enabled"),
        ("fetcher", "allow_private"),
        ("trash", "retention_days"),
        ("trash", "interval_seconds"),
    ] {
        assert!(
            parse(&without_key(yaml, section, key)).is_ok(),
            "{section}.{key} は省略できる"
        );
    }
}

// ---- コマンドラインの引数（未知の引数は無視せず、エラーにする） ----

fn arguments(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

/// CLI-01: 未知の引数・余分な引数は、無視せず、エラーにする。
/// `--show-confg` のような打ち間違いで、設定を表示せずにサーバーが起動することを防ぐ。
#[test]
fn unknown_command_line_arguments_are_rejected_instead_of_starting_the_server() {
    use crate::{Command, parse_arguments};
    assert_eq!(parse_arguments(&arguments(&[])).unwrap(), Command::Serve);
    assert_eq!(
        parse_arguments(&arguments(&["--version"])).unwrap(),
        Command::Version
    );
    assert_eq!(
        parse_arguments(&arguments(&["-v"])).unwrap(),
        Command::Version
    );
    assert_eq!(
        parse_arguments(&arguments(&["--show-config"])).unwrap(),
        Command::ShowConfig
    );
    assert_eq!(
        parse_arguments(&arguments(&["--help"])).unwrap(),
        Command::Help
    );
    for bad in [
        &["--show-confg"][..],
        &["serve"][..],
        &["--version", "--show-config"][..],
    ] {
        let error = parse_arguments(&arguments(bad)).expect_err("エラーになる");
        let message = format!("{error:#}");
        assert!(message.contains("未知の引数です"), "{message}");
        assert!(message.contains("使い方: doc-db"), "{message}");
    }
}
