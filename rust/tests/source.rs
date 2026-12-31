//! 本文をコピーして DB に置かない（SRC-01〜SRC-05）。
//!
//! `local_path` から登録した文書は、チャンクの本文を DB に持たず、検索のとき実ファイルから復元する。
//! 実ファイルから復元できない文書は、結果から外し、警告に出す。content / url で登録した文書は、
//! 実ファイルが無いので、従来どおり本文を DB に持つ。

use super::spec::Env;
use super::*;

/// 絶対パスのファイルを作る（親は `Workspace` の下）。
fn write(directory: &Workspace, name: &str, bytes: &[u8]) -> String {
    let file = fs::canonicalize(&directory.0).unwrap().join(name);
    fs::write(&file, bytes).unwrap();
    file.to_string_lossy().into_owned()
}

async fn query(env: &mut Env, series: &str, mode: &str, text: &str) -> Value {
    env.mcp
        .tool(
            "query",
            json!({"key":"test","series":series,"query":text,"mode":mode}),
        )
        .await
}

fn texts(result: &Value) -> Vec<String> {
    result["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["text"].as_str().unwrap().to_owned())
        .collect()
}

fn warnings(result: &Value) -> Vec<String> {
    result["warnings"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|item| item.as_str().unwrap().to_owned())
                .collect()
        })
        .unwrap_or_default()
}

/// SRC-01: local_path の文書は、本文を DB に持たない（チャンクの本文は空）。ハッシュと実ファイルの場所は持つ。
/// content の文書は、実ファイルが無いので、本文を DB に持つ。
#[tokio::test]
async fn only_documents_without_an_original_file_keep_their_body_in_the_database() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = write(&directory, "a.md", "# A\nfrom the original file".as_bytes());
    let result = env
        .upsert(
            "test",
            "main",
            json!([
                {"path":"a.md","local_path":file},
                {"path":"b.md","content":"# B\nsent inline"},
            ]),
        )
        .await;
    assert_eq!(result["processed"], 2, "{result}");

    let stored = |sql: &str| env.count(sql);
    assert_eq!(
        stored(
            "SELECT COUNT(*) FROM chunks c JOIN records r ON r.id=c.record_id WHERE r.file_id='a.md' AND c.text!=''"
        ),
        0,
        "local_path の本文が DB にある"
    );
    assert_eq!(
        stored(
            "SELECT COUNT(*) FROM chunks c JOIN records r ON r.id=c.record_id WHERE r.file_id='b.md' AND c.text='# B\nsent inline'"
        ),
        1,
        "content の本文は DB に持つ"
    );
    assert_eq!(
        stored("SELECT COUNT(*) FROM chunks WHERE chunk_hash IS NULL"),
        0,
        "全チャンクがハッシュを持つ（SRC-03）"
    );
    let location: String = Connection::open(&env.db)
        .unwrap()
        .query_row(
            "SELECT local_path FROM records WHERE file_id='a.md'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(location, file);
    assert_eq!(
        stored("SELECT COUNT(*) FROM records WHERE file_id='b.md' AND local_path IS NOT NULL"),
        0
    );
    env.finish().await;
}

/// SRC-02: 検索結果の本文は、実ファイルから復元した、そのチャンクの本文になる（全モード）。
/// 複数のチャンクを持つ文書でも、ヒットしたチャンクの本文と見出しが合う。
#[tokio::test]
async fn query_returns_the_body_restored_from_the_original_file_in_every_mode() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = write(
        &directory,
        "doc.md",
        "# A\nalpha body\n## B\nbeta body unique\n## C\ngamma body".as_bytes(),
    );
    env.upsert("test", "main", json!([{"path":"doc.md","local_path":file}]))
        .await;
    for mode in ["grep", "lex", "all", "emb"] {
        let result = query(&mut env, "main", mode, "beta body unique").await;
        let hit = result["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["heading_path"] == "A > B")
            .unwrap_or_else(|| panic!("{mode}: 見出し A > B のチャンクがない: {result}"));
        assert_eq!(hit["text"], "## B\nbeta body unique", "{mode}: {result}");
        assert!(warnings(&result).is_empty(), "{mode}: {result}");
    }
    env.finish().await;
}

/// SRC-02: 登録時と同じ正規化（BOM の除去・改行の統一）を行うので、BOM と CRLF のファイルでも、
/// 復元した本文は登録時のチャンクと同じになる（日本語の本文を含む）。
#[tokio::test]
async fn the_restored_body_is_normalized_like_at_registration() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = write(
        &directory,
        "jp.md",
        "\u{feff}# 見出し\r\n本文です\r\n二行目です\r\n".as_bytes(),
    );
    env.upsert("test", "main", json!([{"path":"jp.md","local_path":file}]))
        .await;
    let result = query(&mut env, "main", "grep", "二行目").await;
    assert_eq!(
        texts(&result),
        ["# 見出し\n本文です\n二行目です"],
        "{result}"
    );
    env.finish().await;
}

/// SRC-04: 実ファイルが読めない（消えた）文書は、結果から外し、警告に出す。他の文書の検索は続く。クラッシュしない。
#[tokio::test]
async fn a_missing_original_file_is_skipped_with_a_warning_and_other_documents_still_match() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = write(&directory, "gone.md", "# G\nshared word in file".as_bytes());
    env.upsert(
        "test",
        "main",
        json!([
            {"path":"gone.md","local_path":file},
            {"path":"inline.md","content":"# I\nshared word inline"},
        ]),
    )
    .await;
    fs::remove_file(&file).unwrap();

    let result = query(&mut env, "main", "grep", "shared word").await;
    assert_eq!(texts(&result), ["# I\nshared word inline"], "{result}");
    let notes = warnings(&result);
    assert_eq!(notes.len(), 1, "{result}");
    assert!(
        notes[0].contains("original unavailable") && notes[0].contains("gone.md"),
        "{result}"
    );
    env.finish().await;
}

/// SRC-04: 登録後に内容が変わった実ファイルは、本文を返さず、結果から外し、警告に出す（誤った本文を返さない）。
/// 再登録（同期）すれば、新しい内容で検索できる。
#[tokio::test]
async fn a_changed_original_file_is_skipped_until_it_is_registered_again() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = write(&directory, "doc.md", "# T\nold sentence here".as_bytes());
    let documents = json!([{"path":"doc.md","local_path":file}]);
    env.upsert("test", "main", documents.clone()).await;

    fs::write(&file, "# T\nnew sentence here, longer than before").unwrap();
    let stale = query(&mut env, "main", "all", "sentence").await;
    assert!(texts(&stale).is_empty(), "{stale}");
    assert!(
        warnings(&stale)
            .iter()
            .any(|note| note.contains("original unavailable") && note.contains("再同期")),
        "{stale}"
    );

    let result = env.upsert("test", "main", documents).await;
    assert_eq!(result["processed"], 1, "{result}");
    let fresh = query(&mut env, "main", "grep", "new sentence").await;
    assert_eq!(
        texts(&fresh),
        ["# T\nnew sentence here, longer than before"]
    );
    assert!(warnings(&fresh).is_empty(), "{fresh}");
    env.finish().await;
}

/// SRC-05: 同じ内容のファイルを別の場所から登録し直すと（ブランチの切り替え）、Embedding は再計算せず、
/// 実ファイルの場所が新しい方になる。元の場所のファイルが無くなっても、前の series を検索できる。
#[tokio::test]
async fn registering_the_same_content_from_another_location_updates_the_location_without_embedding()
{
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let content = "# T\nbranch independent sentence";
    let first = write(&directory, "first.md", content.as_bytes());
    let second = write(&directory, "second.md", content.as_bytes());

    env.upsert(
        "test",
        "main",
        json!([{"path":"doc.md","local_path":first}]),
    )
    .await;
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let switched = env
        .upsert(
            "test",
            "feat",
            json!([{"path":"doc.md","local_path":second}]),
        )
        .await;
    assert_eq!(switched["skipped"], 1, "{switched}");
    assert_eq!(
        env.embed_calls.load(Ordering::SeqCst),
        calls,
        "同じ内容は再計算しない（DIF-02）"
    );
    let location: String = Connection::open(&env.db)
        .unwrap()
        .query_row("SELECT local_path FROM records", [], |row| row.get(0))
        .unwrap();
    assert_eq!(location, second);
    // SRC-05: 場所は series ごとに持つ。main は first、feat は second を、それぞれ指す。
    let per_series: Vec<(String, String)> = {
        let connection = Connection::open(&env.db).unwrap();
        let mut statement = connection
            .prepare("SELECT series,local_path FROM series_keys ORDER BY series")
            .unwrap();
        statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        per_series,
        [
            ("feat".to_owned(), second.clone()),
            ("main".to_owned(), first.clone())
        ]
    );

    // main のファイルが消えても、feat は、自分のファイルから本文を復元する（main は、自分のファイルが無いので警告する）。
    fs::remove_file(&first).unwrap();
    let feat = query(&mut env, "feat", "grep", "branch independent").await;
    assert_eq!(texts(&feat), [content], "{feat}");
    assert!(warnings(&feat).is_empty(), "{feat}");
    let main = query(&mut env, "main", "grep", "branch independent").await;
    assert!(texts(&main).is_empty(), "{main}");
    assert_eq!(warnings(&main).len(), 1, "{main}");
    env.finish().await;
}

/// SRC-03: 本文を DB に持たない文書でも、Embedding が欠けたチャンクだけを、次の登録で補う（skip しない）。
/// 欠けたチャンクの特定は、本文ではなく、チャンクのハッシュで行う。
#[tokio::test]
async fn a_missing_embedding_of_a_file_document_is_filled_by_chunk_hash() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let mut body = String::from("# Big\n");
    for index in 0..150 {
        body.push_str(&format!("## S{index}\nsection number {index} text\n"));
        if index == 120 {
            body.push_str("FAILMARK\n");
        }
    }
    let file = write(&directory, "big.md", body.as_bytes());
    let documents = json!([{"path":"big.md","local_path":file}]);
    *env.fail_on.lock().unwrap() = Some("FAILMARK".to_owned());
    let result = env.upsert("test", "main", documents.clone()).await;
    assert_eq!(result["errors"][0]["code"], "EMBEDDING_FAILED", "{result}");
    let total = env.count("SELECT COUNT(*) FROM chunks");
    assert_eq!(env.count("SELECT COUNT(*) FROM embeddings"), 100);
    assert_eq!(env.count("SELECT COUNT(*) FROM chunks WHERE text!=''"), 0);

    *env.fail_on.lock().unwrap() = None;
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let filled = env.upsert("test", "main", documents.clone()).await;
    assert_eq!(filled["processed"], 1, "{filled}");
    assert_eq!(filled["skipped"], 0, "{filled}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls + 1);
    assert_eq!(env.count("SELECT COUNT(*) FROM embeddings"), total);
    let again = env.upsert("test", "main", documents).await;
    assert_eq!(again["skipped"], 1, "{again}");
    env.finish().await;
}

/// SRC-06: 旧版で登録した文書（実ファイルの場所を持たず、本文を DB に持つ）は、そのまま検索できる。
/// 同じ内容を local_path で登録し直しても、Embedding は再計算せず、本文は DB のものを返し続ける（DIF-02）。
#[tokio::test]
async fn a_document_registered_by_an_older_version_keeps_working_and_is_not_embedded_again() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let content = "# T\nlegacy body sentence";
    env.upsert("test", "main", json!([{"path":"doc.md","content":content}]))
        .await;
    // 旧版の登録を再現する: 場所とハッシュを持たない。
    env.exec("UPDATE chunks SET chunk_hash=NULL");
    let file = write(&directory, "doc.md", content.as_bytes());
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let again = env
        .upsert("test", "main", json!([{"path":"doc.md","local_path":file}]))
        .await;
    assert_eq!(again["skipped"], 1, "{again}");
    assert_eq!(env.embed_calls.load(Ordering::SeqCst), calls);
    assert_eq!(
        env.count("SELECT COUNT(*) FROM records WHERE local_path IS NOT NULL"),
        0,
        "旧版の record は、場所を持たないまま"
    );
    fs::remove_file(&file).unwrap();
    let result = query(&mut env, "main", "grep", "legacy body").await;
    assert_eq!(texts(&result), [content], "{result}");
    assert!(warnings(&result).is_empty(), "{result}");
    env.finish().await;
}

#[tokio::test]
async fn missing_vectors_never_contribute_embedding_ranks() {
    let mut env = Env::new().await;
    env.upsert(
        "test",
        "main",
        json!([{"path":"doc.md","content":"# T\nneedle"}]),
    )
    .await;
    env.exec("DELETE FROM embeddings");
    for mode in ["emb", "hybrid"] {
        let result = query(&mut env, "main", mode, "unrelated").await;
        assert!(texts(&result).is_empty(), "{result}");
    }
    let result = query(&mut env, "main", "hybrid", "needle").await;
    assert_eq!(
        result["results"][0]["origin_signals"],
        json!(["lex"]),
        "{result}"
    );
    env.finish().await;
}

#[tokio::test]
async fn changed_section_excludes_the_whole_document() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let file = write(&directory, "doc.md", b"# A\nneedle\n# B\noriginal");
    env.upsert("test", "main", json!([{"path":"doc.md","local_path":file}]))
        .await;
    fs::write(&file, "# A\nneedle\n# B\nchanged").unwrap();
    let result = query(&mut env, "main", "lex", "needle").await;
    assert_eq!(warnings(&result).len(), 1, "{result}");
    assert!(texts(&result).is_empty(), "{result}");
    env.finish().await;
}

#[tokio::test]
async fn inline_registration_detaches_only_its_own_source_without_reembedding() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let content = "# A\nneedle\n# B\nsecond";
    let file = write(&directory, "doc.md", content.as_bytes());
    for series in ["main", "other"] {
        env.upsert("test", series, json!([{"path":"doc.md","local_path":file}]))
            .await;
    }
    let calls = env.embed_calls.load(Ordering::SeqCst);
    let result = env
        .upsert("test", "main", json!([{"path":"doc.md","content":content}]))
        .await;
    assert_eq!(result["skipped"], 1, "{result}");
    assert_eq!(calls, env.embed_calls.load(Ordering::SeqCst));
    fs::remove_file(file).unwrap();
    let result = query(&mut env, "main", "lex", "needle").await;
    assert_eq!(texts(&result).len(), 1, "{result}");
    assert!(warnings(&result).is_empty());
    let other = query(&mut env, "other", "lex", "needle").await;
    assert!(texts(&other).is_empty(), "{other}");
    assert_eq!(warnings(&other).len(), 1);
    // 実ファイルを更新しても、main は保存した本文を使い続ける。
    let new_file = write(&directory, "new.md", content.as_bytes());
    let docs = json!([{"path":"doc.md","local_path":new_file}]);
    env.upsert("test", "other", docs.clone()).await;
    fs::remove_file(&new_file).unwrap();
    assert_eq!(
        texts(&query(&mut env, "main", "lex", "needle").await).len(),
        1
    );
    write(&directory, "new.md", content.as_bytes());
    env.upsert("test", "main", docs).await;
    assert_eq!(env.count("SELECT COUNT(*) FROM chunks WHERE text!=''"), 0);
    assert_eq!(calls, env.embed_calls.load(Ordering::SeqCst));
    // series の場所がない既存データは record の場所から復元する。
    env.exec("UPDATE series_keys SET local_path=NULL WHERE series='main'");
    assert_eq!(
        texts(&query(&mut env, "main", "lex", "needle").await).len(),
        1
    );
    env.finish().await;
}

/// 実ファイルの record に本文を直接登録して、分割が保存時と合わないときは、登録し直す（失敗し続けない）。
#[tokio::test]
async fn inline_registration_rebuilds_a_record_whose_split_no_longer_matches() {
    let mut env = Env::new().await;
    let directory = Workspace::new();
    let content = "# A\nneedle\n# B\nsecond";
    let file = write(&directory, "doc.md", content.as_bytes());
    env.upsert(
        "test",
        "other",
        json!([{"path":"doc.md","local_path":file}]),
    )
    .await;
    // 保存時の分割と、今の分割が食い違う状態を作る。
    env.exec("UPDATE records SET chunk_size=5");
    let result = env
        .upsert("test", "main", json!([{"path":"doc.md","content":content}]))
        .await;
    assert_eq!(result["failed"], 0, "{result}");
    assert_eq!(result["processed"], 1, "{result}");
    for series in ["main", "other"] {
        let found = query(&mut env, series, "lex", "needle").await;
        assert_eq!(texts(&found).len(), 1, "{series}: {found}");
        assert!(warnings(&found).is_empty(), "{series}: {found}");
    }
    env.finish().await;
}
