use crate::config::{Config, Select};
use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::Value;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

pub(crate) fn set(select: Select) -> Result<()> {
    let home = std::env::home_dir().context("ホームディレクトリを解決できません")?;
    let config = home.join(".doc-db/doc-db.yaml");
    if matches!(fs::symlink_metadata(&config), Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        Config::load(true)?;
    }
    let path = config
        .canonicalize()
        .with_context(|| format!("設定ファイルを開けません: {}", config.display()))?;
    ensure!(path.is_file(), "設定ファイルが通常のファイルではありません");
    let before = fs::read_to_string(&path)?;
    if Config::parse(before.as_bytes(), &home)?.provider.select == select {
        return Ok(());
    }
    let after = edit(&before, select)?;
    Config::parse(after.as_bytes(), &home)?;
    replace(&path, &before, &after)
}

fn edit(before: &str, select: Select) -> Result<String> {
    // 設定値以外の行・コメントを保持する。自動編集できない YAML は変更前にエラーにする。
    let mut expected: Value = serde_saphyr::from_str(before)?;
    let root = expected
        .as_object_mut()
        .context("YAML のルートがマップではありません")?;
    let had_provider = root.contains_key("provider");
    let provider = root
        .entry("provider")
        .or_insert_with(|| serde_json::json!({}));
    let provider = provider
        .as_object_mut()
        .context("provider がマップではありません")?;
    provider.insert("select".into(), Value::String(select.as_str().into()));

    let eol = if before.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let mut after = before.to_owned();
    if !had_provider {
        // ドキュメント終端がある場合は、その直前に節を挿入する。
        let end = Regex::new(r"(?m)^\.\.\.[ \t]*(?:#[^\r\n]*)?\r?$")?;
        let at = end.find(before).map_or(before.len(), |m| m.start());
        let prefix = if at > 0 && !before[..at].ends_with('\n') {
            eol
        } else {
            ""
        };
        after.insert_str(
            at,
            &format!("{prefix}provider:{eol}  select: {}{eol}", select.as_str()),
        );
    } else {
        let section = Regex::new(r"(?m)^provider:[ \t]*(?:#[^\r\n]*)?\r?\n")?;
        let header = section.find(before).context(
            "provider をブロック形式（provider: の下に設定を書く形式）にすると自動更新できます",
        )?;
        let block = &before[header.end()..];
        let next = Regex::new(r"(?m)^[^ \t\r\n#]")?;
        let block = &block[..next.find(block).map_or(block.len(), |m| m.start())];
        let setting = Regex::new(
            r#"(?m)^ +select:[ \t]+(?P<value>openai|local|auto|"openai"|"local"|"auto"|'openai'|'local'|'auto')[ \t]*(?:#[^\r\n]*)?\r?$"#,
        )?;
        if let Some(value) = setting.captures(block).and_then(|c| c.name("value")) {
            let old = value.as_str();
            let new = match old.as_bytes()[0] {
                quote @ (b'\'' | b'"') => {
                    format!("{q}{}{q}", select.as_str(), q = char::from(quote))
                }
                _ => select.as_str().to_owned(),
            };
            after.replace_range(
                header.end() + value.start()..header.end() + value.end(),
                &new,
            );
        } else {
            let member = Regex::new(r"(?m)^( +)[^ \t\r\n#]")?;
            let indent = member
                .captures(block)
                .and_then(|c| c.get(1))
                .map_or("  ", |m| m.as_str());
            after.insert_str(
                header.end(),
                &format!("{indent}select: {}{eol}", select.as_str()),
            );
        }
    }
    let actual: Value = serde_saphyr::from_str(&after)
        .context("この形式の provider.select は自動更新できません")?;
    ensure!(
        actual == expected,
        "YAML の他の設定を保てないため変更しませんでした"
    );
    Ok(after)
}

fn replace(path: &Path, before: &str, after: &str) -> Result<()> {
    let dir = path.parent().context("設定ディレクトリがありません")?;
    let temp = dir.join(format!(".doc-db.yaml.{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        file.set_permissions(fs::metadata(path)?.permissions())?;
        file.write_all(after.as_bytes())?;
        file.sync_all()?;
        ensure!(
            fs::read_to_string(path)? == before,
            "設定が別の操作で更新されました。再実行してください"
        );
        fs::rename(&temp, path)?;
        File::open(dir)?
            .sync_all()
            .context("設定を書き換えましたが、ディレクトリの同期に失敗しました")
    })();
    if temp.exists() {
        fs::remove_file(&temp).context("設定変更の一時ファイルを削除できません")?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_set_preserves_other_values_comments_and_line_endings() {
        let before = "provider: # 設定\r\n  select: 'auto' # 選択\r\n  probe_timeout_seconds: 31\r\nserver:\r\n  port: 58080\r\n";
        assert_eq!(
            edit(before, Select::Local).unwrap(),
            before.replace("'auto'", "'local'")
        );
    }

    #[test]
    fn provider_set_adds_an_omitted_section_or_value() {
        assert_eq!(
            edit("server: {}\n...\n", Select::Local).unwrap(),
            "server: {}\nprovider:\n  select: local\n...\n"
        );
        assert_eq!(
            edit("provider:\n    probe_timeout_seconds: 31\n", Select::Openai).unwrap(),
            "provider:\n    select: openai\n    probe_timeout_seconds: 31\n"
        );
    }

    #[test]
    fn provider_set_declines_unsupported_layout() {
        assert!(edit("provider: {select: auto}\n", Select::Local).is_err());
    }
}
