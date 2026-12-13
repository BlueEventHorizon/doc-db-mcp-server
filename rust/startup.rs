use std::io::{self, Write};

/// フォアグラウンド起動と LaunchAgent の待受確認に共通の進捗通知。
/// 接続先や認証情報を含まない固定メッセージだけを渡す。
pub fn report(message: &'static str) {
    if let Err(error) = writeln!(io::stdout().lock(), "doc-db[startup] {message}") {
        tracing::debug!(%error, "起動進捗を標準出力へ書き込めません");
    }
}
