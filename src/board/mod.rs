//! AI 向け掲示板。中継（bus、mcp、store）とは状態もロックも分ける。

// Task 5（起動への組み込み）で allow を外す
#[allow(dead_code)]
pub mod keys;

use std::io::{self, Write};
use std::path::Path;

/// 掲示板のファイルを置き換える。ディレクトリは 0700、ファイルは 0600。
///
/// 一時ファイルに書いて fsync してから rename する。途中で落ちても壊れた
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

    let tmp = dir.join(format!("{name}.tmp"));
    // 前回の残りがあると権限を引き継いでしまうので、作り直す
    match std::fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, dir.join(name))
}
