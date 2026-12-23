//! 投稿の追記専用ログ。上限を超えた古い投稿はアーカイブへ移し、削除はしない。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

const FILE: &str = "posts.jsonl";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Post {
    pub id: u64,
    pub at: u64,
    pub from: String,
    pub to: Vec<String>,
    pub thread: u64,
    pub body: String,
}

/// 保持する投稿の上限。バイト数は改行を含む行の長さの合計で数える。
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub max_posts: usize,
    pub max_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_posts: 5_000,
            max_bytes: 16 * 1024 * 1024,
        }
    }
}

/// 読み出しの条件。`after` と `before` はその id を含まない。
#[derive(Clone, Debug)]
pub struct Query {
    pub after: Option<u64>,
    pub before: Option<u64>,
    pub thread: Option<u64>,
    pub agent: Option<String>,
    pub limit: usize,
}

impl Query {
    fn matches(&self, p: &Post) -> bool {
        self.after.is_none_or(|id| p.id > id)
            && self.before.is_none_or(|id| p.id < id)
            && self.thread.is_none_or(|t| p.thread == t)
            && self
                .agent
                .as_ref()
                .is_none_or(|a| p.from == *a || p.to.contains(a))
    }
}

/// 追記側の状態。
enum Appender {
    Ready(File),
    /// 書き直しに失敗した。次の追記の前にディレクトリを fsync して開き直す
    Reopen,
    /// ファイルの末尾が信用できない。再起動まで追記を断る
    Broken,
}

pub struct Log {
    dir: PathBuf,
    limits: Limits,
    posts: VecDeque<Post>,
    bytes: usize,
    next_id: u64,
    file: Appender,
}

impl Log {
    /// 改行のない最終行は捨てる（応答を返していない）。それ以外の壊れ方は、
    /// ファイルに手を付けずに失敗させる。
    pub fn open(dir: &Path, limits: Limits) -> io::Result<Log> {
        let path = dir.join(FILE);
        let text = match std::fs::read(&path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };

        let complete = text.as_deref().map_or(0, |t| {
            t.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1)
        });
        let mut posts: VecDeque<Post> = VecDeque::new();
        if let Some(text) = &text {
            for line in text[..complete].split_inclusive(|&b| b == b'\n') {
                let post: Post = serde_json::from_slice(line)?;
                if posts.back().is_some_and(|last| post.id != last.id + 1) {
                    return Err(invalid(format!("投稿の id が飛んでいます: {}", post.id)));
                }
                posts.push_back(post);
            }
        }
        // 空で続行すると、通し番号が巻き戻ってアーカイブを上書きする
        if posts.is_empty() && !archives(dir)?.is_empty() {
            return Err(invalid(format!(
                "アーカイブがあるのに {FILE} に投稿がありません"
            )));
        }

        if text.is_none() {
            super::write_private(dir, FILE, b"")?;
        }
        let file = append_handle(&path)?;
        if text.is_some_and(|t| t.len() > complete) {
            eprintln!("{FILE} の途中で切れた最終行を捨てます");
            file.set_len(complete as u64)?;
            file.sync_all()?;
        }

        Ok(Log {
            dir: dir.to_path_buf(),
            limits,
            next_id: posts.back().map_or(1, |p| p.id + 1),
            posts,
            bytes: complete,
            file: Appender::Ready(file),
        })
    }

    /// fsync まで済んでから成功を返す。`post.id` は `next_id()` でなければならない。
    pub fn append(&mut self, post: Post) -> io::Result<()> {
        if post.id != self.next_id {
            return Err(invalid(format!("次の id は {} です", self.next_id)));
        }
        let line = line(&post)?;
        if matches!(self.file, Appender::Reopen) {
            // rename が永続化していないファイルには、追記の応答を返さない
            super::sync_dir(&self.dir)?;
            self.file = Appender::Ready(append_handle(&self.dir.join(FILE))?);
        }
        let Appender::Ready(file) = &mut self.file else {
            return Err(io::Error::other(
                "ログが壊れたおそれがあるため追記できません",
            ));
        };
        let len = file.metadata()?.len();
        if let Err(e) = file.write_all(&line).and_then(|()| file.sync_data()) {
            if let Err(e) = file.set_len(len).and_then(|()| file.sync_data()) {
                let _ = writeln!(io::stderr(), "{FILE} を追記前の長さに戻せません: {e}");
                self.file = Appender::Broken;
            }
            return Err(e);
        }

        self.next_id += 1;
        self.bytes += line.len();
        self.posts.push_back(post);
        if (self.posts.len() > self.limits.max_posts || self.bytes > self.limits.max_bytes)
            && let Err(e) = self.rotate()
        {
            // 投稿は保存できている。次の追記でやり直す
            let _ = writeln!(io::stderr(), "古い投稿をアーカイブへ移せません: {e}");
        }
        Ok(())
    }

    /// 古い半分をアーカイブに確定させてから、残りで `posts.jsonl` を書き直す。
    /// 間で落ちても重複するだけで、読み出しは保持中の側を使う。
    fn rotate(&mut self) -> io::Result<()> {
        let half = self.posts.len() / 2;
        if half == 0 {
            return Ok(());
        }
        let mut old = Vec::new();
        for post in self.posts.iter().take(half) {
            old.extend(line(post)?);
        }
        let mut rest = Vec::new();
        for post in self.posts.iter().skip(half) {
            rest.extend(line(post)?);
        }
        let name = archive_name(self.posts[0].id);
        super::write_private(&self.dir, &name, &old)?;

        // 失敗しても rename は済んでいることがあるので、今のハンドルは使わない
        self.file = Appender::Reopen;
        super::write_private(&self.dir, FILE, &rest)?;
        self.file = Appender::Ready(append_handle(&self.dir.join(FILE))?);

        self.posts.drain(..half);
        self.bytes = rest.len();
        Ok(())
    }

    /// 保持中の投稿。
    pub fn posts(&self) -> &VecDeque<Post> {
        &self.posts
    }

    pub fn next_id(&self) -> u64 {
        self.next_id
    }

    /// 保持中の最初の id。投稿が無ければ 1。
    pub fn oldest_id(&self) -> u64 {
        self.posts.front().map_or(1, |p| p.id)
    }

    /// 投稿が無ければ 0。
    pub fn latest_id(&self) -> u64 {
        self.next_id - 1
    }

    /// アーカイブを含めて、id の昇順で返す。`after` があれば古い側から、
    /// なければ新しい側から `limit` 件。
    pub fn read(&self, q: &Query) -> io::Result<Vec<Post>> {
        if let Some(after) = q.after {
            return self
                .ascending(after, q.before)?
                .filter(|post| post.as_ref().map_or(true, |p| q.matches(p)))
                .take(q.limit)
                .map(|post| post.map(Cow::into_owned))
                .collect();
        }

        // 新しい順に集めて、最後に並べ直す
        let mut found: Vec<Post> = self
            .posts
            .iter()
            .rev()
            .filter(|p| q.matches(p))
            .take(q.limit)
            .cloned()
            .collect();
        let firsts = archives(&self.dir)?;
        for (i, &first) in firsts.iter().enumerate().rev() {
            if q.before.is_some_and(|before| first >= before) {
                continue;
            }
            let rest = q.limit - found.len();
            if rest == 0 {
                break;
            }
            // ファイルは古い順なので、条件に合う末尾の rest 件だけを持つ
            let mut tail = VecDeque::new();
            for post in self.archived(&firsts, i)? {
                let post = post?;
                if q.matches(&post) {
                    tail.push_back(post);
                    if tail.len() > rest {
                        tail.pop_front();
                    }
                }
            }
            found.extend(tail.into_iter().rev());
        }
        found.reverse();
        Ok(found)
    }

    /// id が `after` より後の投稿を、アーカイブから保持中まで昇順で返す。読むのは進めた分だけ。
    /// `before` 以降から始まるアーカイブは開かない。
    pub fn ascending(
        &self,
        after: u64,
        before: Option<u64>,
    ) -> io::Result<impl Iterator<Item = io::Result<Cow<'_, Post>>>> {
        // 監査画面が繰り返し読むので、要らないアーカイブは開かない
        let wanted = after.saturating_add(1);
        let firsts = if wanted < self.oldest_id() {
            archives(&self.dir)?
        } else {
            Vec::new()
        };
        let needed: Vec<usize> = (0..firsts.len())
            .filter(|&i| {
                before.is_none_or(|before| firsts[i] < before)
                    && firsts.get(i + 1).is_none_or(|&next| next > wanted)
            })
            .collect();
        let archived = needed.into_iter().flat_map(move |i| {
            let (posts, error) = match self.archived(&firsts, i) {
                Ok(posts) => (Some(posts), None),
                Err(e) => (None, Some(Err(e))),
            };
            error.into_iter().chain(posts.into_iter().flatten())
        });
        Ok(archived
            .map(|post| post.map(Cow::Owned))
            .chain(self.posts.iter().map(|p| Ok(Cow::Borrowed(p))))
            .filter(move |post| post.as_ref().map_or(true, |p| p.id > after)))
    }

    /// `firsts[i]` のアーカイブを1行ずつ読む。次のアーカイブか保持中の範囲に
    /// 入ったら打ち切るので、重なりがあっても同じ投稿は一度しか返らない。
    fn archived(
        &self,
        firsts: &[u64],
        i: usize,
    ) -> io::Result<impl Iterator<Item = io::Result<Post>> + use<>> {
        let oldest = self.oldest_id();
        let end = firsts.get(i + 1).map_or(oldest, |&next| next.min(oldest));
        let file = File::open(self.dir.join(archive_name(firsts[i])))?;
        Ok(BufReader::new(file)
            .split(b'\n')
            .map(|line| Ok(serde_json::from_slice::<Post>(&line?)?))
            .take_while(move |post| post.as_ref().map_or(true, |p| p.id < end)))
    }
}

fn archive_name(first: u64) -> String {
    format!("archive-{first}.jsonl")
}

/// アーカイブの先頭 id を数値順に返す。ディレクトリが無ければ空。
fn archives(dir: &Path) -> io::Result<Vec<u64>> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut ids = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let id: Option<u64> = name.to_str().and_then(|n| {
            n.strip_prefix("archive-")?
                .strip_suffix(".jsonl")?
                .parse()
                .ok()
        });
        ids.extend(id);
    }
    ids.sort_unstable();
    Ok(ids)
}

fn append_handle(path: &Path) -> io::Result<File> {
    std::fs::OpenOptions::new().append(true).open(path)
}

fn line(post: &Post) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(post)?;
    line.push(b'\n');
    Ok(line)
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// テストごとの一時ディレクトリ。終了時に消す。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p =
                std::env::temp_dir().join(format!("agent-relay-log-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Self(p)
        }

        fn file(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn post(id: u64) -> Post {
        Post {
            id,
            at: 100 + id,
            from: "muse".into(),
            to: vec![],
            thread: id,
            body: format!("本文{id}"),
        }
    }

    fn open(dir: &TempDir) -> Log {
        Log::open(&dir.0, Limits::default()).unwrap()
    }

    fn small(dir: &TempDir) -> Log {
        let limits = Limits {
            max_posts: 4,
            ..Limits::default()
        };
        Log::open(&dir.0, limits).unwrap()
    }

    fn fill(log: &mut Log, n: u64) {
        for _ in 0..n {
            log.append(post(log.next_id())).unwrap();
        }
    }

    fn query() -> Query {
        Query {
            after: None,
            before: None,
            thread: None,
            agent: None,
            limit: 200,
        }
    }

    fn ids(log: &Log, q: Query) -> Vec<u64> {
        log.read(&q).unwrap().iter().map(|p| p.id).collect()
    }

    fn lines(posts: &[Post]) -> String {
        posts
            .iter()
            .map(|p| serde_json::to_string(p).unwrap() + "\n")
            .collect()
    }

    fn write(dir: &TempDir, name: &str, bytes: &[u8]) {
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.file(name), bytes).unwrap();
    }

    #[test]
    fn 再起動しても投稿と通し番号が残る() {
        let dir = TempDir::new("reopen");
        let mut log = open(&dir);
        assert_eq!((log.oldest_id(), log.latest_id(), log.next_id()), (1, 0, 1));
        fill(&mut log, 3);
        drop(log);

        let log = open(&dir);
        let posts: Vec<Post> = log.posts().iter().cloned().collect();
        assert_eq!(posts, [post(1), post(2), post(3)]);
        assert_eq!((log.oldest_id(), log.latest_id(), log.next_id()), (1, 3, 4));
    }

    #[test]
    fn 次の番号でない投稿は書かない() {
        let dir = TempDir::new("wrong-id");
        let mut log = open(&dir);
        assert!(log.append(post(2)).is_err());
        assert_eq!(std::fs::read(dir.file("posts.jsonl")).unwrap(), b"");
    }

    #[cfg(unix)]
    #[test]
    fn 作ったものは持ち主しか読めない() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let dir = TempDir::new("mode");
        let mut log = small(&dir);
        assert_eq!(mode(dir.0.clone()), 0o700);
        assert_eq!(mode(dir.file("posts.jsonl")), 0o600);

        fill(&mut log, 5);
        assert_eq!(mode(dir.0.clone()), 0o700);
        assert_eq!(mode(dir.file("posts.jsonl")), 0o600);
        assert_eq!(mode(dir.file("archive-1.jsonl")), 0o600);
    }

    #[test]
    fn 改行のない最終行だけを捨てる() {
        // 2つ目は日本語の文字の途中で切れた場合
        let cut = "{\"id\":4,\"body\":\"本".as_bytes();
        // 3つ目は読める行でも、改行が無ければ応答を返していないので捨てる
        let parsable = serde_json::to_vec(&post(4)).unwrap();
        for (name, tail) in [
            ("tail", &b"{\"id\":4,\"at\""[..]),
            ("mid-char", &cut[..cut.len() - 1]),
            ("parsable", &parsable[..]),
        ] {
            let dir = TempDir::new(name);
            let mut bytes = lines(&[post(1), post(2), post(3)]).into_bytes();
            bytes.extend_from_slice(tail);
            write(&dir, "posts.jsonl", &bytes);

            let mut log = open(&dir);
            assert_eq!(log.posts().len(), 3);
            fill(&mut log, 1);
            drop(log);
            assert_eq!(open(&dir).posts().len(), 4);
        }
    }

    #[test]
    fn 途中の行が壊れていれば開かない() {
        let dir = TempDir::new("broken");
        let text = format!(
            "{}壊れた行\n{}{{\"id\"",
            lines(&[post(1)]),
            lines(&[post(2)])
        );
        write(&dir, "posts.jsonl", text.as_bytes());

        assert!(Log::open(&dir.0, Limits::default()).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.file("posts.jsonl")).unwrap(),
            text
        );
    }

    #[test]
    fn 通し番号が飛んでいれば開かない() {
        let dir = TempDir::new("gap");
        write(&dir, "posts.jsonl", lines(&[post(1), post(3)]).as_bytes());
        assert!(Log::open(&dir.0, Limits::default()).is_err());
    }

    #[test]
    fn 上限を超えると古い半分をアーカイブへ移す() {
        let dir = TempDir::new("rotate");
        let mut log = small(&dir);
        fill(&mut log, 5);

        assert_eq!(
            std::fs::read_to_string(dir.file("archive-1.jsonl")).unwrap(),
            lines(&[post(1), post(2)])
        );
        assert_eq!(log.oldest_id(), 3);
        assert_eq!(ids(&log, query()), [1, 2, 3, 4, 5]);

        // 書き直した後の追記が、新しいファイルに入る
        fill(&mut log, 1);
        drop(log);
        let log = small(&dir);
        assert_eq!((log.oldest_id(), log.latest_id()), (3, 6));
        assert_eq!(ids(&log, query()), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn バイト数の上限でもアーカイブへ移す() {
        let dir = TempDir::new("bytes");
        let limits = Limits {
            max_posts: 100,
            max_bytes: lines(&[post(1), post(2), post(3)]).len(),
        };
        let mut log = Log::open(&dir.0, limits).unwrap();
        fill(&mut log, 3);
        assert_eq!(log.oldest_id(), 1);
        fill(&mut log, 1);
        assert_eq!(log.oldest_id(), 3);
    }

    #[test]
    fn アーカイブに失敗しても投稿は成功し次の追記で移す() {
        let dir = TempDir::new("retry");
        let mut log = small(&dir);
        // 同じ名前のディレクトリがあると rename できない
        std::fs::create_dir(dir.file("archive-1.jsonl")).unwrap();
        fill(&mut log, 5);
        assert_eq!(log.posts().len(), 5);

        std::fs::remove_dir(dir.file("archive-1.jsonl")).unwrap();
        fill(&mut log, 1);
        drop(log);
        assert_eq!(ids(&small(&dir), query()), [1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn アーカイブ直後に落ちても重複しない() {
        let dir = TempDir::new("crash");
        let all = [post(1), post(2), post(3), post(4)];
        write(&dir, "posts.jsonl", lines(&all).as_bytes());
        write(&dir, "archive-1.jsonl", lines(&all[..2]).as_bytes());

        let mut log = small(&dir);
        assert_eq!(ids(&log, query()), [1, 2, 3, 4]);
        fill(&mut log, 1);
        drop(log);
        let log = small(&dir);
        assert_eq!(log.oldest_id(), 3);
        assert_eq!(ids(&log, query()), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn アーカイブだけが残っていれば開かない() {
        let dir = TempDir::new("orphan");
        write(&dir, "archive-1.jsonl", lines(&[post(1)]).as_bytes());
        assert!(Log::open(&dir.0, Limits::default()).is_err());
        assert!(!dir.file("posts.jsonl").exists());

        // 空の posts.jsonl でも同じ
        write(&dir, "posts.jsonl", b"");
        assert!(Log::open(&dir.0, Limits::default()).is_err());
    }

    #[test]
    fn 要らないアーカイブは開かない() {
        let dir = TempDir::new("skip");
        let mut log = small(&dir);
        fill(&mut log, 9); // アーカイブは 1、3、5。保持は 7 から
        std::fs::write(dir.file("archive-1.jsonl"), "壊れた行\n").unwrap();

        let after = |id| Query {
            after: Some(id),
            ..query()
        };
        assert_eq!(ids(&log, after(6)), [7, 8, 9]);
        assert_eq!(ids(&log, after(u64::MAX)), [0u64; 0]);
        // 次のアーカイブが after + 1 から始まるので、1 は読まなくてよい
        assert_eq!(ids(&log, after(2)), [3, 4, 5, 6, 7, 8, 9]);
        assert!(log.read(&after(1)).is_err());
        assert!(log.read(&after(0)).is_err());
    }

    #[test]
    fn 重なったアーカイブでも一度ずつ昇順で返す() {
        let dir = TempDir::new("overlap");
        let all: Vec<Post> = (1..=8).map(post).collect();
        write(&dir, "archive-1.jsonl", lines(&all[..4]).as_bytes());
        write(&dir, "archive-3.jsonl", lines(&all[2..6]).as_bytes());
        write(&dir, "posts.jsonl", lines(&all[6..]).as_bytes());

        let log = open(&dir);
        assert_eq!(ids(&log, query()), [1, 2, 3, 4, 5, 6, 7, 8]);
        let after = Query {
            after: Some(1),
            ..query()
        };
        assert_eq!(ids(&log, after), [2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn before以降のアーカイブは開かない() {
        let dir = TempDir::new("before");
        let mut log = small(&dir);
        fill(&mut log, 9);
        std::fs::write(dir.file("archive-5.jsonl"), "壊れた行\n").unwrap();

        for after in [None, Some(0)] {
            let q = Query {
                after,
                before: Some(5),
                ..query()
            };
            assert_eq!(ids(&log, q), [1, 2, 3, 4]);
        }
    }

    #[test]
    fn 書き直しに失敗しても追記を続けて後で移せる() {
        let dir = TempDir::new("rewrite-fail");
        let mut log = small(&dir);
        // 一時ファイルと同じ名前のディレクトリがあると、書き直しだけが失敗する
        std::fs::create_dir(dir.file("posts.jsonl.tmp")).unwrap();
        fill(&mut log, 5);
        assert!(dir.file("archive-1.jsonl").exists());
        assert_eq!(log.posts().len(), 5);

        // 開き直せない間は追記を断り、直れば再起動なしで続けられる
        std::fs::rename(dir.file("posts.jsonl"), dir.file("away")).unwrap();
        assert!(log.append(post(6)).is_err());
        std::fs::rename(dir.file("away"), dir.file("posts.jsonl")).unwrap();
        fill(&mut log, 2);

        std::fs::remove_dir(dir.file("posts.jsonl.tmp")).unwrap();
        fill(&mut log, 1);
        assert!(log.oldest_id() > 1);
        assert_eq!(ids(&log, query()), [1, 2, 3, 4, 5, 6, 7, 8]);
        drop(log);
        assert_eq!(ids(&small(&dir), query()), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn 条件で絞り込める() {
        let dir = TempDir::new("filter");
        let mut log = small(&dir);
        for id in 1..=9 {
            let mut p = post(id);
            match id {
                1 | 8 => p.from = "duet".into(),
                3 => p.to = vec!["duet".into()],
                6 => p.thread = 2,
                _ => {}
            }
            log.append(p).unwrap();
        }
        // アーカイブは複数あり、8 と 9 などが保持中
        assert!(dir.file("archive-3.jsonl").exists());
        assert!(log.oldest_id() > 3);

        let q = |after, before, limit| Query {
            after,
            before,
            limit,
            ..query()
        };
        assert_eq!(ids(&log, q(Some(2), None, 4)), [3, 4, 5, 6]);
        assert_eq!(ids(&log, q(None, Some(6), 3)), [3, 4, 5]);
        assert_eq!(ids(&log, q(Some(1), Some(5), 200)), [2, 3, 4]);
        assert_eq!(ids(&log, q(None, None, 6)), [4, 5, 6, 7, 8, 9]);
        assert_eq!(ids(&log, q(None, None, 0)), [0u64; 0]);
        let thread = Query {
            thread: Some(2),
            ..query()
        };
        assert_eq!(ids(&log, thread), [2, 6]);
        let agent = |limit| Query {
            agent: Some("duet".into()),
            limit,
            ..query()
        };
        assert_eq!(ids(&log, agent(200)), [1, 3, 8]);
        assert_eq!(ids(&log, agent(2)), [3, 8]);
    }
}
