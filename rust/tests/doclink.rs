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

/// SRC-05: 実ファイルの場所は series ごとに持つ。同じ内容の文書を 2 つのワークツリー（series）が持つと record は 1 つになるが、
/// 場所は series ごとに残る。一方のファイルだけを再同期の前に編集しても、もう一方の series の検索は、自分のファイルから本文を復元する。
/// 編集した側は、登録時と内容が違うので、本文を返さず警告する（取りこぼしを黙って出さない）。
#[tokio::test]
async fn two_series_sharing_one_record_each_keep_their_own_file_location() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let content = "# T\nshared sentence in both worktrees";
    let a = write(&base, "wt_a/doc.md", content);
    let b = write(&base, "wt_b/doc.md", content);
    sync(&mut env, "wt-a", json!([{"path":"doc.md","local_path":a}])).await;
    sync(&mut env, "wt-b", json!([{"path":"doc.md","local_path":b}])).await;

    fs::write(&b, "# T\nedited only in worktree b").unwrap();
    let untouched = search(&mut env, "wt-a", "grep", "shared sentence").await;
    assert_eq!(hits(&untouched), [pair("doc.md", content)], "{untouched}");
    assert!(no_warnings(&untouched), "{untouched}");
    let edited = search(&mut env, "wt-b", "grep", "shared sentence").await;
    assert!(hits(&edited).is_empty(), "{edited}");
    assert!(!no_warnings(&edited), "{edited}");

    // 逆に、wt-a のファイルが消えても、wt-b（内容が戻っていれば）は自分のファイルから復元される。
    fs::write(&b, content).unwrap();
    fs::remove_file(&a).unwrap();
    let restored = search(&mut env, "wt-b", "grep", "shared sentence").await;
    assert_eq!(hits(&restored), [pair("doc.md", content)], "{restored}");
    assert!(no_warnings(&restored), "{restored}");
    env.finish().await;
}

/// SRC-07 / SRC-02: `chunker.max_chunk_size` を変えて再起動しても、未変更の実ファイルは、登録時と同じチャンクで
/// 復元できる（検索結果から外れず、警告も出ない）。再同期（Embedding が揃っているので skipped）も、結果を変えない。
/// 検出できる破り方: 検索時に、現在の設定で再分割する（登録時の分割条件を使わない）。
#[tokio::test]
async fn changing_the_chunk_size_does_not_make_unchanged_files_unsearchable() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let lines: Vec<String> = (1..=6)
        .map(|n| format!("第{n}段落の本文です。固有の語 alpha{n} を含みます。"))
        .collect();
    let content = format!("# 見出し\n{}", lines.join("\n\n"));
    let file = write(&base, "doc.md", &content);
    let documents = json!([{"path":"doc.md","local_path":file}]);
    sync(&mut env, "main", documents.clone()).await;
    let before = search(&mut env, "main", "grep", "alpha3").await;
    assert_eq!(hits(&before).len(), 1, "{before}");
    assert!(no_warnings(&before), "{before}");

    // 登録時（既定の 1500 文字）より、はるかに小さい値に変えて再起動する。
    let mut env = env
        .restart_with(|cfg| cfg.chunker.max_chunk_size = 40)
        .await;
    let after = search(&mut env, "main", "grep", "alpha3").await;
    assert_eq!(hits(&after), hits(&before), "{after}");
    assert!(no_warnings(&after), "{after}");

    let resynced = sync(&mut env, "main", documents).await;
    assert_eq!(
        (resynced["processed"].clone(), resynced["skipped"].clone()),
        (json!(0), json!(1)),
        "{resynced}"
    );
    let again = search(&mut env, "main", "grep", "alpha3").await;
    assert_eq!(hits(&again), hits(&before), "{again}");
    assert!(no_warnings(&again), "{again}");
    env.finish().await;
}

/// SRC-05: series ごとの場所の列が無い旧版の DB は、起動時に列が追加され、場所は、record の場所を引き継ぐ。
/// 追加は一度だけで、次に開いたときに、series の場所を上書きしない。
#[test]
fn a_database_of_an_older_version_keeps_its_locations_per_series() {
    let workspace = Workspace::new();
    let db = workspace.0.join("legacy.sqlite");
    seed_legacy_sqlite(&db, "# 見出し\n旧版の本文");
    let connection = Connection::open(&db).unwrap();
    // 旧版の DB には、series の場所の列が無い（record の場所の列は、あった版もある）。
    connection
        .execute_batch(
            "ALTER TABLE records ADD COLUMN local_path TEXT;
             UPDATE records SET local_path='/old/place.md';",
        )
        .unwrap();
    drop(connection);

    let locations = || -> Vec<Option<String>> {
        let connection = Connection::open(&db).unwrap();
        let mut statement = connection
            .prepare("SELECT local_path FROM series_keys ORDER BY record_id,series")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    drop(crate::store::Store::open(db.to_str().unwrap(), 3).unwrap());
    let migrated = locations();
    assert!(!migrated.is_empty(), "旧版の series の紐づけが残っている");
    assert!(
        migrated
            .iter()
            .all(|location| location.as_deref() == Some("/old/place.md")),
        "{migrated:?}"
    );

    Connection::open(&db)
        .unwrap()
        .execute("UPDATE series_keys SET local_path='/new/place.md'", [])
        .unwrap();
    drop(crate::store::Store::open(db.to_str().unwrap(), 3).unwrap());
    assert!(
        locations()
            .iter()
            .all(|location| location.as_deref() == Some("/new/place.md")),
        "二度目の起動で series の場所を上書きしてはならない"
    );
}

/// SRC-07: 登録時の大きさを持たない旧版の record（実ファイルを指す）は、次の再同期（Embedding が揃っているのでスキップ）で、
/// 現在の設定の値に固定される。その後に `max_chunk_size` を変えても、変えていないファイルは検索から外れない。
/// 検出できる破り方: スキップされる再同期が、大きさを書かない（NULL のまま、設定変更で再び消える）。
#[tokio::test]
async fn a_record_of_an_older_version_is_pinned_to_the_current_size_by_the_next_sync() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let lines: Vec<String> = (1..=6)
        .map(|n| format!("第{n}段落の本文です。固有の語 alpha{n} を含みます。"))
        .collect();
    let content = format!("# 見出し\n{}", lines.join("\n\n"));
    let file = write(&base, "doc.md", &content);
    let documents = json!([{"path":"doc.md","local_path":file}]);
    sync(&mut env, "main", documents.clone()).await;
    let before = search(&mut env, "main", "grep", "alpha3").await;
    assert_eq!(hits(&before).len(), 1, "{before}");

    // 旧版の登録を再現する: 大きさを持たない。
    env.exec("UPDATE records SET chunk_size=NULL");
    let resynced = sync(&mut env, "main", documents).await;
    assert_eq!(resynced["skipped"], 1, "{resynced}");
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE chunk_size IS NOT NULL"),
        1,
        "スキップされる再同期でも、大きさを固定する"
    );

    let mut env = env
        .restart_with(|cfg| cfg.chunker.max_chunk_size = 40)
        .await;
    let after = search(&mut env, "main", "grep", "alpha3").await;
    assert_eq!(hits(&after), hits(&before), "{after}");
    assert!(no_warnings(&after), "{after}");
    env.finish().await;
}

/// SRC-07 / DIF-02: Embedding が欠けた実ファイルの record は、`max_chunk_size` を変えた後の再同期でも、登録時と同じ分割で、
/// 欠けたチャンクだけを補う（全チャンクを Embedding し直さない）。
/// 検出できる破り方: 補完の再分割に、現在の設定を使う（分割が合わず、全チャンクを登録し直す）。
#[tokio::test]
async fn filling_a_missing_embedding_after_a_size_change_does_not_embed_everything_again() {
    let mut env = Env::new().await;
    let workspace = Workspace::new();
    let base = root(&workspace);
    let mut body = String::from("# Big\n");
    for index in 0..150 {
        body.push_str(&format!("## S{index}\nsection number {index} text\n"));
        if index == 120 {
            body.push_str("FAILMARK\n");
        }
    }
    let file = write(&base, "big.md", &body);
    let documents = json!([{"path":"big.md","local_path":file}]);
    *env.fail_on.lock().unwrap() = Some("FAILMARK".to_owned());
    let failed = env
        .mcp
        .tool(
            "upsert_documents",
            json!({"key":"test","series":"main","documents":documents.clone()}),
        )
        .await;
    assert_eq!(failed["errors"][0]["code"], "EMBEDDING_FAILED", "{failed}");
    let total = env.count("SELECT COUNT(*) FROM chunks");
    assert_eq!(env.count("SELECT COUNT(*) FROM embeddings"), 100);

    // 1 セクションが 20 文字を超えるので、小さい設定では、現在の設定で分割し直すと、チャンクの数が変わる。
    let mut env = env
        .restart_with(|cfg| cfg.chunker.max_chunk_size = 20)
        .await;
    let filled = env
        .mcp
        .tool(
            "upsert_documents",
            json!({"key":"test","series":"main","documents":documents}),
        )
        .await;
    assert_eq!(filled["processed"], 1, "{filled}");
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        1,
        "欠けた 50 チャンクを、1 回の呼び出しで補う（全チャンクを作り直さない）"
    );
    assert_eq!(env.count("SELECT COUNT(*) FROM chunks"), total);
    assert_eq!(env.count("SELECT COUNT(*) FROM embeddings"), total);
    env.finish().await;
}

/// SRC-07: 登録時の分割条件の列が無い旧版の DB は、起動時に列が追加され、旧版の record は NULL のまま
/// （検索時は、現在の設定で再分割する）。起動し直しても、値を変えない。
#[test]
fn a_database_of_an_older_version_gets_the_chunk_size_column_without_a_value() {
    let workspace = Workspace::new();
    let db = workspace.0.join("legacy.sqlite");
    seed_legacy_sqlite(&db, "# 見出し\n旧版の本文");
    let sizes = || -> Vec<Option<i64>> {
        let connection = Connection::open(&db).unwrap();
        let mut statement = connection
            .prepare("SELECT chunk_size FROM records ORDER BY id")
            .unwrap();
        statement
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    drop(crate::store::Store::open(db.to_str().unwrap(), 3).unwrap());
    let migrated = sizes();
    assert!(!migrated.is_empty(), "旧版の record が残っている");
    assert!(migrated.iter().all(Option::is_none), "{migrated:?}");

    Connection::open(&db)
        .unwrap()
        .execute("UPDATE records SET chunk_size=40", [])
        .unwrap();
    drop(crate::store::Store::open(db.to_str().unwrap(), 3).unwrap());
    assert!(
        sizes().iter().all(|size| *size == Some(40)),
        "二度目の起動で値を変えてはならない"
    );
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
