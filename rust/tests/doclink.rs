//! doc-link との接続で起きる、文書の一生（改名・移動・削除・編集・全削除・再同期）のテスト（CMP-01・SYN・SRC）。
//!
//! doc-link は、`sync_documents` に `{path, local_path}` だけの完全な一覧（0 件でも）を渡し、
//! 検索結果の `path` を、同期した path と完全一致させて文書に対応づける。ここでは、その呼び出しの形のまま、
//! ファイルの改名・移動・削除・編集が起きても、検索結果が正しいこと（消えた文書が混ざらない・新しい文書が見つかる・
//! 余計な Embedding を計算しない・実ファイルを触らない）を確かめる。

use super::spec::Env;
use super::*;

/// 絶対パスのファイルを作る（親ディレクトリも作る。`root` は `Workspace` の下）。
fn write(root: &Path, name: &str, content: &str) -> String {
    let file = root.join(name);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(&file, content).unwrap();
    file.to_string_lossy().into_owned()
}

fn root(workspace: &Workspace) -> PathBuf {
    fs::canonicalize(&workspace.0).unwrap()
}

/// doc-link と同じ形で同期し、完了まで待つ（`key` は `test`）。
async fn sync(env: &mut Env, series: &str, documents: Value) -> Value {
    let started = env
        .mcp
        .tool(
            "sync_documents",
            json!({"key":"test","series":series,"documents":documents}),
        )
        .await;
    let id = started["job_id"].as_str().unwrap().to_owned();
    for _ in 0..2000 {
        let job = env.mcp.tool("get_sync_status", json!({"job_id":id})).await;
        if job["status"] != "running" {
            assert_eq!(job["status"], "done", "{job}");
            assert_eq!(job["failed"], 0, "{job}");
            return job;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("同期タイムアウト");
}

async fn search(env: &mut Env, series: &str, mode: &str, text: &str) -> Value {
    env.mcp
        .tool(
            "query",
            json!({"key":"test","series":series,"query":text,"mode":mode,"top_n":20}),
        )
        .await
}

/// 検索結果の `(path, text)` を、path・本文の順に並べて返す。
fn hits(result: &Value) -> Vec<(String, String)> {
    let mut found: Vec<_> = result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| {
            (
                hit["path"].as_str().unwrap().to_owned(),
                hit["text"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    found.sort();
    found
}

fn no_warnings(result: &Value) -> bool {
    result["warnings"]
        .as_array()
        .is_none_or(|warnings| warnings.is_empty())
}

fn pair(path: &str, text: &str) -> (String, String) {
    (path.to_owned(), text.to_owned())
}

/// SRC-05 / DIF-02 / LEX-03: 文書の識別子（path。DLID など）が変わらなければ、ファイルの改名・移動では、
/// Embedding を再計算せず、実ファイルの場所だけを新しい方に更新する。検索は、新しい場所の本文を返し、
/// 質問に書かれたファイル名は、新しいファイル名にだけ一致する（古いファイル名には一致しない）。
#[tokio::test]
async fn moving_and_renaming_a_file_under_a_stable_identifier_does_not_embed_again() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let content = "# 名刺\n名刺の登録手順の説明";
    let old = write(&base, "old_dir/old_name.md", content);
    let id = "DLID-aaaaaaaaaaaa";

    let first = sync(&mut env, "main", json!([{"path":id,"local_path":old}])).await;
    assert_eq!(first["processed"], 1, "{first}");
    let calls = env.embed_calls.load(Ordering::SeqCst);

    let new = write(&base, "new_dir/new_name.md", content);
    fs::remove_file(&old).unwrap();
    let moved = sync(&mut env, "main", json!([{"path":id,"local_path":new}])).await;
    assert_eq!(
        (moved["processed"].clone(), moved["skipped"].clone()),
        (json!(0), json!(1)),
        "{moved}"
    );
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        calls,
        "改名・移動では Embedding を再計算しない"
    );

    for mode in ["grep", "lex", "all"] {
        let result = search(&mut env, "main", mode, "名刺の登録手順").await;
        assert_eq!(hits(&result), [pair(id, content)], "{mode}: {result}");
        assert!(no_warnings(&result), "{mode}: {result}");
    }
    let by_new_name = search(&mut env, "main", "grep", "new_name.md").await;
    assert_eq!(hits(&by_new_name), [pair(id, content)], "{by_new_name}");
    let by_old_name = search(&mut env, "main", "grep", "old_name.md").await;
    assert!(hits(&by_old_name).is_empty(), "{by_old_name}");
    env.finish().await;
}

/// SYN-03 / DIF-01: path が変わる改名（doc-link が path に相対パスを使う場合）は、新しい path の文書の登録と、
/// 古い path の切り離しになる。検索には新しい path だけが現れ、古い path は、実ファイルが無くても、
/// 警告も結果も出さない（切り離された文書は、実ファイルを読まない）。
#[tokio::test]
async fn renaming_a_file_whose_path_is_its_identifier_replaces_the_old_document() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let content = "# 設計\n同じ本文の設計書";
    let old = write(&base, "specs/old.md", content);
    sync(
        &mut env,
        "main",
        json!([{"path":"specs/old.md","local_path":old}]),
    )
    .await;
    let calls = env.embed_calls.load(Ordering::SeqCst);

    let new = write(&base, "specs/new.md", content);
    fs::remove_file(&old).unwrap();
    let job = sync(
        &mut env,
        "main",
        json!([{"path":"specs/new.md","local_path":new}]),
    )
    .await;
    assert_eq!(job["processed"], 1, "{job}");
    assert_eq!(job["deleted_paths_marked"], 1, "{job}");
    assert!(
        env.embed_calls.load(Ordering::SeqCst) > calls,
        "新しい path は、新しい文書として Embedding を計算する（DIF-01）"
    );

    for mode in ["grep", "all"] {
        let result = search(&mut env, "main", mode, "同じ本文の設計書").await;
        assert_eq!(
            hits(&result),
            [pair("specs/new.md", content)],
            "{mode}: {result}"
        );
        assert!(no_warnings(&result), "{mode}: {result}");
    }
    env.finish().await;
}

/// SYN-03 / SYN-04: 実ファイルが消えて、doc-link が一覧から外したとき、その文書は検索に現れない（警告も出ない）。
/// 同じ内容のファイルが戻って、一覧に再び含まれたら、Embedding を再計算せずに、また検索できる。
#[tokio::test]
async fn a_file_left_out_of_the_list_disappears_from_search_and_returns_when_restored() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let a_text = "# A\nshared sentence in a";
    let b_text = "# B\nshared sentence in b";
    let a = write(&base, "a.md", a_text);
    let b = write(&base, "b.md", b_text);
    let both = json!([{"path":"a.md","local_path":a},{"path":"b.md","local_path":b}]);
    sync(&mut env, "main", both.clone()).await;

    fs::remove_file(&a).unwrap();
    let only_b = json!([{"path":"b.md","local_path":b}]);
    let job = sync(&mut env, "main", only_b).await;
    assert_eq!(job["deleted_paths_marked"], 1, "{job}");
    for mode in ["grep", "all"] {
        let result = search(&mut env, "main", mode, "shared sentence").await;
        assert_eq!(hits(&result), [pair("b.md", b_text)], "{mode}: {result}");
        assert!(no_warnings(&result), "{mode}: {result}");
    }

    write(&base, "a.md", a_text);
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let restored = sync(&mut env, "main", both).await;
    assert_eq!(
        (restored["processed"].clone(), restored["skipped"].clone()),
        (json!(0), json!(2)),
        "{restored}"
    );
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    let result = search(&mut env, "main", "grep", "shared sentence").await;
    assert_eq!(
        hits(&result),
        [pair("a.md", a_text), pair("b.md", b_text)],
        "{result}"
    );
    assert!(no_warnings(&result), "{result}");
    env.finish().await;
}

/// SYN-01 / SYN-03: 0 件の一覧は、その series の文書をすべて切り離す（エラーにならない）。
/// 検索は、結果も警告も出さない。実ファイルは触らない。
#[tokio::test]
async fn an_empty_list_detaches_every_file_document_and_leaves_the_files_alone() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let file = write(&base, "a.md", "# A\nlonely sentence");
    sync(&mut env, "main", json!([{"path":"a.md","local_path":file}])).await;

    let job = sync(&mut env, "main", json!([])).await;
    assert_eq!(job["deleted_paths_marked"], 1, "{job}");
    for mode in ["grep", "lex", "emb", "all"] {
        let result = search(&mut env, "main", mode, "lonely sentence").await;
        assert!(hits(&result).is_empty(), "{mode}: {result}");
        assert!(no_warnings(&result), "{mode}: {result}");
    }
    assert_eq!(fs::read_to_string(&file).unwrap(), "# A\nlonely sentence");
    env.finish().await;
}

/// DIF-03 / SRC-02: 編集したファイルを同期し直すと、検索は新しい本文だけを返す（古い本文は残らない・重複しない）。
/// 同じ内容の再同期は、何も再計算しない。
#[tokio::test]
async fn an_edited_file_replaces_the_old_text_once_it_is_synced_again() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let file = write(&base, "a.md", "# T\nold unique sentence");
    let documents = json!([{"path":"a.md","local_path":file}]);
    sync(&mut env, "main", documents.clone()).await;

    fs::write(&file, "# T\nnew unique sentence").unwrap();
    let job = sync(&mut env, "main", documents.clone()).await;
    assert_eq!(job["processed"], 1, "{job}");

    let old = search(&mut env, "main", "grep", "old unique").await;
    assert!(hits(&old).is_empty(), "{old}");
    for mode in ["grep", "all"] {
        let result = search(&mut env, "main", mode, "new unique sentence").await;
        assert_eq!(
            hits(&result),
            [pair("a.md", "# T\nnew unique sentence")],
            "{mode}: {result}"
        );
        assert!(no_warnings(&result), "{mode}: {result}");
    }
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE file_id='a.md'"),
        1
    );

    let calls = env.embed_calls.load(Ordering::SeqCst);
    let again = sync(&mut env, "main", documents).await;
    assert_eq!(
        (again["processed"].clone(), again["skipped"].clone()),
        (json!(0), json!(1)),
        "{again}"
    );
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    env.finish().await;
}

/// DEL-01 / DEL-03 / SRC-01: 索引から文書を消す操作（`delete_documents`・`delete_series`・回収）は、
/// 実ファイルを、消さず、書き換えない。
#[tokio::test]
async fn removing_documents_from_the_index_never_touches_the_original_files() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let a = write(&base, "a.md", "# A\nbody of a");
    let b = write(&base, "b.md", "# B\nbody of b");
    let documents = json!([{"path":"a.md","local_path":a},{"path":"b.md","local_path":b}]);
    sync(&mut env, "main", documents.clone()).await;
    sync(&mut env, "feat", documents).await;

    env.mcp
        .tool(
            "delete_documents",
            json!({"key":"test","series":"main","paths":["a.md"]}),
        )
        .await;
    env.mcp
        .tool("delete_series", json!({"key":"test","series":"feat"}))
        .await;
    sync(&mut env, "main", json!([])).await;
    env.server.sweep(false).await;

    assert_eq!(fs::read_to_string(&a).unwrap(), "# A\nbody of a");
    assert_eq!(fs::read_to_string(&b).unwrap(), "# B\nbody of b");
    env.finish().await;
}

/// SRC-02 / CHK-01: 実ファイルから復元したチャンクは、同じ文章を `content` で登録したときのチャンクと、
/// 見出し階層パスも本文も同じになる。doc-link の文書の形（先頭の frontmatter・見出し末尾の DLID・
/// コードブロックの中の `#`・日本語・CRLF）で確かめる。登録時と検索時の分割が食い違うと、落ちる。
#[tokio::test]
async fn a_file_document_returns_the_same_chunks_as_the_same_text_registered_inline() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let text = "---\ndoc_link_id: DLID-aaaaaaaaaaaa\n---\n# 名刺スキャン DLID-bbbbbbbbbbbb\n共通語 の概要です。\n\n## 手順 DLID-cccccccccccc\n共通語 を読み取る。\n\n```sh\n# コメントの行\necho 共通語\n```\n\n### 詳細 DLID-dddddddddddd\n共通語 の詳細。\n";
    let file = write(&base, "doc.md", &text.replace('\n', "\r\n"));
    sync(
        &mut env,
        "file",
        json!([{"path":"doc.md","local_path":file}]),
    )
    .await;
    env.upsert("test", "inline", json!([{"path":"doc.md","content":text}]))
        .await;

    let chunks = |result: &Value| -> Vec<(String, String)> {
        let mut found: Vec<_> = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| {
                (
                    hit["heading_path"].as_str().unwrap().to_owned(),
                    hit["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        found.sort();
        found
    };
    let from_file = search(&mut env, "file", "grep", "共通語").await;
    let inline = search(&mut env, "inline", "grep", "共通語").await;
    assert!(no_warnings(&from_file), "{from_file}");
    assert!(chunks(&inline).len() >= 3, "{inline}");
    assert_eq!(chunks(&from_file), chunks(&inline), "{from_file}\n{inline}");
    assert!(
        chunks(&from_file)
            .iter()
            .any(|(heading, _)| heading.ends_with("DLID-dddddddddddd")),
        "見出し末尾の DLID が heading_path に残る: {from_file}"
    );
    env.finish().await;
}

/// CMP-01 / DOC-06: doc-link は、`os.path.abspath` で作った絶対パス（シンボリックリンクを解決しない）を渡し、
/// 検索結果の `path` を、同期した path と完全一致させて対応づける。日本語・空白・`/` を含む path と series と、
/// リンクを経由した `local_path` でも、結果の `path` は一致し、本文は復元される。同じ内容の再同期は何も再計算しない。
#[cfg(unix)]
#[tokio::test]
async fn paths_series_and_symlinked_locations_round_trip_exactly() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let content = "# 名刺スキャン\n名刺を読み取る機能";
    write(&base, "実体/設計 書/名刺 スキャン.md", content);
    // プロジェクトのルートがリンクの先にある（例: macOS の /var → /private/var）。リンクは解決しない。
    std::os::unix::fs::symlink(base.join("実体"), base.join("link")).unwrap();
    let local = base.join("link/設計 書/名刺 スキャン.md");
    let path = "設計 書/名刺 スキャン.md";
    let series = "feat/名刺 スキャン";
    let documents = json!([{"path":path,"local_path":local.to_string_lossy()}]);

    let first = sync(&mut env, series, documents.clone()).await;
    assert_eq!(first["processed"], 1, "{first}");
    for mode in ["grep", "all"] {
        let result = search(&mut env, series, mode, "名刺を読み取る機能").await;
        assert_eq!(hits(&result), [pair(path, content)], "{mode}: {result}");
        assert!(no_warnings(&result), "{mode}: {result}");
    }
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let again = sync(&mut env, series, documents).await;
    assert_eq!(
        (again["processed"].clone(), again["skipped"].clone()),
        (json!(0), json!(1)),
        "{again}"
    );
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    env.finish().await;
}
