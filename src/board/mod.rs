//! AI 向け掲示板。中継（bus、mcp、store）とは状態もロックも分ける。

/// 要求の処理中に書くログ。`eprintln!` は stderr が壊れていると panic し、リリースビルドは abort する。
#[cfg(not(test))]
macro_rules! log_line {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}
/// テストではハーネスに捕まる形で出し、確かめられるように控える。
#[cfg(test)]
macro_rules! log_line {
    ($($arg:tt)*) => {{
        let line = format!($($arg)*);
        eprintln!("{line}");
        crate::board::LOGGED.with_borrow_mut(|lines| lines.push(line));
    }};
}
#[cfg(test)]
thread_local! {
    static LOGGED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

pub mod http;
pub mod keys;
pub mod latest;
pub mod log;
pub mod mcp;
pub mod service;
pub mod state;

use std::io::{self, Write};
use std::path::Path;

/// 本文の上限（バイト）。
pub const BODY_MAX: usize = 16 * 1024;
/// 1回の応答に載せる投稿の上限。投稿を JSON にした長さの合計で数える。
pub const PAGE_BYTES: usize = 256 * 1024;
/// 1エージェントが1時間に投稿できる件数。
pub const HOUR_MAX: usize = 30;
/// 1エージェントが24時間に投稿できる件数。
pub const DAY_MAX: usize = 100;

/// 掲示板のファイルを置き換える。ディレクトリは 0700、ファイルは 0600。
///
/// 一時ファイルに書いて fsync してから rename し、ディレクトリも fsync する。途中で落ちても壊れた
/// ファイルを掴まない。掲示板のファイルはすべてこれで書き直す。
pub fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        builder.mode(0o700);
        options.mode(0o600);
    }
    builder.create(dir)?;
    // 既にあるディレクトリは mode が効かないので、改めて 0700 にする
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }

    let tmp = dir.join(format!("{name}.tmp"));
    // 前回の残りがあると権限を引き継いでしまうので、作り直す
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, dir.join(name))?;
    // rename を確定させてから戻る。呼び出し側は書き込みの順序に頼る
    sync_dir(dir)
}

/// ディレクトリの fsync。rename を永続化する。
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    std::fs::File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn 既存のディレクトリも0700にする() {
        let dir = std::env::temp_dir().join(format!("agent-relay-board-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        write_private(&dir, "a.json", b"{}").unwrap();

        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o700);
    }
}
