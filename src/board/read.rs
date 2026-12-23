//! ログの読み出し。1ページは件数と、API に載せる JSON の大きさの両方で区切る。

use std::borrow::Cow;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

use serde::Serialize;

use super::{Log, Post, archive_name, archives};
use crate::board::PAGE_BYTES;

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

/// JSON にしたときの長さ。数えるだけで、文字列は持たない。
fn json_len(value: &impl Serialize) -> io::Result<usize> {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value)?;
    Ok(count.0)
}

/// 先頭から `limit` 件と `max` バイトに収まる分を取る。最初の1件は大きさによらず取る。
/// 収まらない次の1件が見つかったら打ち切り、続きがあるとして true を返す。
pub(in crate::board) fn page<T: Serialize>(
    items: impl Iterator<Item = io::Result<T>>,
    limit: usize,
    max: usize,
) -> io::Result<(Vec<T>, bool)> {
    let mut found = Vec::new();
    let mut used = 0;
    for item in items {
        let item = item?;
        let size = json_len(&item)?;
        if found.len() == limit || (!found.is_empty() && used + size > max) {
            return Ok((found, true));
        }
        used += size;
        found.push(item);
    }
    Ok((found, false))
}

impl Log {
    /// アーカイブを含めて、id の昇順で1ページ返す。`after` があれば古い側から、
    /// なければ新しい側から取る。2つ目の値は、その向きに続きがあるか。
    pub fn read(&self, q: &Query) -> io::Result<(Vec<Post>, bool)> {
        self.read_within(q, PAGE_BYTES)
    }

    pub(in crate::board) fn read_within(
        &self,
        q: &Query,
        max: usize,
    ) -> io::Result<(Vec<Post>, bool)> {
        if let Some(after) = q.after {
            let matching = self
                .ascending(after, q.before)?
                .filter(|post| post.as_ref().map_or(true, |p| q.matches(p)));
            let (found, more) = page(matching, q.limit, max)?;
            return Ok((found.into_iter().map(Cow::into_owned).collect(), more));
        }

        // 新しい順に集めて、最後に並べ直す。一度あふれたら、それより古い投稿は足さない
        let mut found = Vec::new();
        let mut used = 0;
        let mut more = false;
        for post in self.posts.iter().rev().filter(|p| q.matches(p)) {
            let size = json_len(post)?;
            if found.len() == q.limit || (!found.is_empty() && used + size > max) {
                more = true;
                break;
            }
            used += size;
            found.push(post.clone());
        }
        let firsts = archives(&self.dir)?;
        for (i, &first) in firsts.iter().enumerate().rev() {
            if more {
                break;
            }
            if q.before.is_some_and(|before| first >= before) {
                continue;
            }
            // ファイルは古い順なので、条件に合う末尾の、ページに収まる分だけを持つ
            let mut tail = VecDeque::new();
            let mut tail_bytes = 0;
            for post in self.archived(&firsts, i)? {
                let post = post?;
                if !q.matches(&post) {
                    continue;
                }
                if found.len() == q.limit {
                    more = true;
                    break;
                }
                let size = json_len(&post)?;
                tail_bytes += size;
                tail.push_back((post, size));
                while found.len() + tail.len() > q.limit
                    || (found.len() + tail.len() > 1 && used + tail_bytes > max)
                {
                    let Some((_, size)) = tail.pop_front() else {
                        break;
                    };
                    tail_bytes -= size;
                    more = true;
                }
            }
            used += tail_bytes;
            found.extend(tail.into_iter().rev().map(|(post, _)| post));
        }
        found.reverse();
        Ok((found, more))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::{BODY_MAX, log::Limits};
    use std::path::PathBuf;

    /// テストごとの一時ディレクトリ。終了時に消す。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("agent-relay-read-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// `n` 件のログ。`body` は何件目か（0 始まり）から本文を作る。
    fn filled(dir: &TempDir, max_posts: usize, n: u64, body: impl Fn(u64) -> String) -> Log {
        let limits = Limits {
            max_posts,
            ..Limits::default()
        };
        let mut log = Log::open(&dir.0, limits).unwrap();
        for i in 0..n {
            log.append(Post {
                id: i + 1,
                at: 0,
                from: "muse".into(),
                to: vec![],
                thread: i + 1,
                body: body(i),
            })
            .unwrap();
        }
        log
    }

    fn query(after: Option<u64>, before: Option<u64>, limit: usize) -> Query {
        Query {
            after,
            before,
            thread: None,
            agent: None,
            limit,
        }
    }

    fn page_of(log: &Log, q: Query, max: usize) -> (Vec<u64>, bool) {
        let (posts, more) = log.read_within(&q, max).unwrap();
        let size: usize = posts.iter().map(|p| json_len(p).unwrap()).sum();
        assert!(posts.len() == 1 || size <= max, "{q:?} {size}");
        (posts.iter().map(|p| p.id).collect(), more)
    }

    /// `more` が偽になるまで `after` で進み、受け取った id を順に返す。
    fn forward(log: &Log, max: usize) -> Vec<u64> {
        let mut seen: Vec<u64> = Vec::new();
        loop {
            let after = seen.last().copied().unwrap_or(0);
            let (ids, more) = page_of(log, query(Some(after), None, 200), max);
            seen.extend(ids);
            if !more {
                return seen;
            }
        }
    }

    /// `more` が偽になるまで `before` で戻り、受け取った id を昇順で返す。
    fn backward(log: &Log, mut before: Option<u64>, max: usize) -> Vec<u64> {
        let mut seen: Vec<u64> = Vec::new();
        loop {
            let (ids, more) = page_of(log, query(None, before, 200), max);
            before = ids.first().copied();
            seen.splice(0..0, ids);
            if !more {
                return seen;
            }
        }
    }

    #[test]
    fn 大きい投稿は件数に届かなくても区切る() {
        // 2つ目はアーカイブをまたぐ
        for (name, max_posts) in [("page", 100), ("page-archived", 8)] {
            let dir = TempDir::new(name);
            let log = filled(&dir, max_posts, 40, |_| "a".repeat(BODY_MAX));
            let all: Vec<u64> = (1..=40).collect();

            // 古い側からは最古を、新しい側からは最新を残し、昇順で返す
            let (ids, more) = page_of(&log, query(Some(0), None, 200), PAGE_BYTES);
            assert!(more && ids.len() > 1);
            assert_eq!(ids, all[..ids.len()]);
            for before in [None, Some(41)] {
                let (ids, more) = page_of(&log, query(None, before, 200), PAGE_BYTES);
                assert!(more && ids.len() > 1);
                assert_eq!(ids, all[40 - ids.len()..]);
            }

            assert_eq!(forward(&log, PAGE_BYTES), all);
            assert_eq!(backward(&log, None, PAGE_BYTES), all);
            assert_eq!(backward(&log, Some(41), PAGE_BYTES), all);
        }
    }

    #[test]
    fn 大きさの違う投稿が混じっても飛ばさない() {
        let dir = TempDir::new("mixed");
        let log = filled(&dir, 4, 20, |i| "a".repeat([10, 900, 300][i as usize % 3]));
        let all: Vec<u64> = (1..=20).collect();

        for max in [200, 500, 1_000, 1_500, 3_000] {
            assert_eq!(forward(&log, max), all, "{max}");
            assert_eq!(backward(&log, None, max), all, "{max}");
        }
    }

    #[test]
    fn 膨らむ本文は膨らんだ大きさで数える() {
        let dir = TempDir::new("escaped");
        // JSON では1文字が6バイトになる
        let log = filled(&dir, 100, 5, |_| "\u{1}".repeat(BODY_MAX));

        let newest = page_of(&log, query(None, None, 200), PAGE_BYTES);
        assert_eq!(newest, (vec![4, 5], true));
        let oldest = page_of(&log, query(Some(0), None, 200), PAGE_BYTES);
        assert_eq!(oldest, (vec![1, 2], true));
    }

    #[test]
    fn 一件で上限を超えても返す() {
        for (name, max_posts) in [("oversized", 100), ("oversized-archived", 4)] {
            let dir = TempDir::new(name);
            let log = filled(&dir, max_posts, 9, |_| "本文".into());
            let all: Vec<u64> = (1..=9).collect();

            assert_eq!(forward(&log, 1), all);
            assert_eq!(backward(&log, None, 1), all);
        }
    }

    #[test]
    fn 丁度limit件で終わるときはmoreが偽() {
        for (name, max_posts) in [("exact", 100), ("exact-archived", 4)] {
            let dir = TempDir::new(name);
            let log = filled(&dir, max_posts, 9, |_| "本文".into());
            for (after, before) in [(Some(0), None), (None, None), (None, Some(10))] {
                let exact = page_of(&log, query(after, before, 9), PAGE_BYTES);
                assert_eq!((exact.0.len(), exact.1), (9, false));
                assert!(page_of(&log, query(after, before, 8), PAGE_BYTES).1);
            }
            // 保持中の分でちょうど埋まっても、控えに古い投稿があれば続きあり
            let retained = log.posts().len();
            let newest = page_of(&log, query(None, None, retained), PAGE_BYTES);
            assert_eq!(newest.1, retained < 9, "{name}");
        }
    }
}
