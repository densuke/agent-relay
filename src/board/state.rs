//! 掲示板の投稿の規則と既読位置。
//!
//! 既読位置は `ack` でしか進まない。途中で切れたセッションは、次に同じ投稿を読み直せる。

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::latest::Latest;
use super::log::{Limits, Log, Post, Query, page};
use super::{BODY_MAX, DAY_MAX, HOUR_MAX, PAGE_BYTES};

const FILE: &str = "cursors.json";
const HOUR: u64 = 60 * 60;
const DAY: u64 = 24 * HOUR;

#[derive(Clone, Debug, Deserialize)]
pub struct NewPost {
    pub body: String,
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub thread: Option<u64>,
}

#[derive(Debug, PartialEq)]
pub enum BoardError {
    Invalid(String),
    TooLarge,
    RateLimited { retry_after: u64 },
    Io(String),
}

#[derive(Debug, Serialize)]
pub struct Unread {
    /// 読んでいる本人の名前。自分の返信を `from` で見分けるために返す
    pub me: String,
    pub posts: Vec<UnreadPost>,
    pub cursor: u64,
    pub latest_id: u64,
    pub oldest_id: u64,
    /// `posts` より後にも未読がある
    pub more: bool,
}

#[derive(Debug, Serialize)]
pub struct UnreadPost {
    #[serde(flatten)]
    pub post: Post,
    pub for_me: bool,
}

#[derive(Debug, Serialize)]
pub struct AgentStatus {
    pub name: String,
    pub cursor: u64,
    /// 保持中の投稿だけを数える
    pub unread: usize,
    /// 既読位置がアーカイブの範囲にあり、実際の未読は `unread` より多いことがある
    pub unread_truncated: bool,
    pub acked_at: Option<u64>,
    pub active: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct Cursor {
    cursor: u64,
    acked_at: Option<u64>,
}

/// serde のエラー文は読んだ値を引用するので、壊れたデータの詳細は伝えない。
fn io_error(e: io::Error) -> BoardError {
    BoardError::Io(match e.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
            "掲示板のデータが壊れています".into()
        }
        _ => e.to_string(),
    })
}

/// 開けない理由は標準エラーに出るので、ファイル名と種類だけにする。
fn open_error(file: &str, e: io::Error) -> io::Error {
    let reason = match e.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => "データが壊れています".into(),
        _ => e.to_string(),
    };
    io::Error::new(e.kind(), format!("{file}: {reason}"))
}

pub struct Board {
    dir: PathBuf,
    log: Log,
    cursors: BTreeMap<String, Cursor>,
    latest: Latest,
}

impl Board {
    /// 既読位置が壊れているか、最新の投稿より先を指していれば開かない。
    /// 続行すると、そのエージェントが以後の投稿を見落とす。
    pub fn open(dir: &Path, limits: Limits) -> io::Result<Board> {
        // アーカイブの不整合もここで失敗するが、起点は posts.jsonl
        let log = Log::open(dir, limits).map_err(|e| open_error("posts.jsonl", e))?;
        let cursors: BTreeMap<String, Cursor> = match std::fs::read(dir.join(FILE)) {
            Ok(text) => serde_json::from_slice(&text).map_err(|e| open_error(FILE, e.into()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(open_error(FILE, e)),
        };
        if cursors.values().any(|c| c.cursor > log.latest_id()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{FILE} の既読位置が最新の投稿より先です"),
            ));
        }
        Ok(Board {
            dir: dir.to_path_buf(),
            latest: Latest::load(&log),
            log,
            cursors,
        })
    }

    /// 拒否した投稿は、番号も件数の枠も消費しない。
    pub fn post(
        &mut self,
        from: &str,
        new: NewPost,
        active_agents: &[String],
        now: u64,
    ) -> Result<Post, BoardError> {
        if new.body.trim().is_empty() {
            return Err(BoardError::Invalid("本文が空です".into()));
        }
        if new.body.len() > BODY_MAX {
            return Err(BoardError::TooLarge);
        }
        let mut to: Vec<String> = Vec::new();
        for name in new.to {
            if !active_agents.contains(&name) {
                return Err(BoardError::Invalid("知らない宛先があります".into()));
            }
            if !to.contains(&name) {
                to.push(name);
            }
        }
        if let Some(thread) = new.thread
            && !self.has_thread(thread)
        {
            return Err(BoardError::Invalid(format!("話題 {thread} はありません")));
        }
        let retry_after = self
            .wait(from, now, HOUR, HOUR_MAX)
            .max(self.wait(from, now, DAY, DAY_MAX));
        if retry_after > 0 {
            return Err(BoardError::RateLimited { retry_after });
        }

        let id = self.log.next_id();
        let post = Post {
            id,
            at: now,
            from: from.into(),
            to,
            thread: new.thread.unwrap_or(id),
            body: new.body,
        };
        self.log.append(post.clone()).map_err(io_error)?;
        self.latest.note(&post);
        Ok(post)
    }

    /// 保持中の話題の先頭か、アーカイブ済みの範囲の id。
    fn has_thread(&self, id: u64) -> bool {
        let oldest = self.log.oldest_id();
        (1..oldest).contains(&id)
            || self
                .log
                .posts()
                .iter()
                .any(|p| p.id == id && p.thread == id)
    }

    /// 直近 `window` 秒の投稿が `max` 件あれば、枠が空くまでの秒数。空きがあれば 0。
    fn wait(&self, from: &str, now: u64, window: u64, max: usize) -> u64 {
        let mut times: Vec<u64> = self
            .log
            .posts()
            .iter()
            .filter(|p| p.from == from && now.saturating_sub(p.at) < window)
            .map(|p| p.at)
            .collect();
        // 時計が戻ると id の順と時刻の順がずれるので、時刻で並べる
        times.sort_unstable();
        times
            .len()
            .checked_sub(max)
            .map_or(0, |i| times[i].saturating_add(window).saturating_sub(now))
    }

    /// 保持中の、`id` より後の自分以外の投稿。
    fn others<'a>(&'a self, agent: &'a str, id: u64) -> impl Iterator<Item = &'a Post> {
        self.log
            .posts()
            .iter()
            .filter(move |p| p.id > id && p.from != agent)
    }

    fn cursor(&self, agent: &str) -> Cursor {
        self.cursors.get(agent).copied().unwrap_or_default()
    }

    /// 既読位置が保持範囲より古ければ、アーカイブも読む。
    pub fn unread(&self, agent: &str, after: u64, limit: usize) -> Result<Unread, BoardError> {
        self.unread_within(agent, after, limit, PAGE_BYTES)
    }

    fn unread_within(
        &self,
        agent: &str,
        after: u64,
        limit: usize,
        max: usize,
    ) -> Result<Unread, BoardError> {
        let cursor = self.cursor(agent).cursor;
        let others = self
            .log
            .ascending(cursor.max(after), None)
            .map_err(io_error)?
            .filter(|post| post.as_ref().map_or(true, |p| p.from != agent))
            .map(|post| {
                post.map(|post| UnreadPost {
                    for_me: post.to.is_empty() || post.to.iter().any(|name| name == agent),
                    post: post.into_owned(),
                })
            });
        let (posts, more) = page(others, limit, max).map_err(io_error)?;
        Ok(Unread {
            me: agent.into(),
            posts,
            cursor,
            latest_id: self.log.latest_id(),
            oldest_id: self.log.oldest_id(),
            more,
        })
    }

    /// 既読位置を進める。戻る指定と再送は、今の位置を返すだけ。
    pub fn ack(&mut self, agent: &str, id: u64, now: u64) -> Result<u64, BoardError> {
        if id > self.log.latest_id() {
            return Err(BoardError::Invalid(format!("投稿 {id} はまだありません")));
        }
        let current = self.cursor(agent).cursor;
        if id <= current {
            return Ok(current);
        }
        let mut cursors = self.cursors.clone();
        cursors.insert(
            agent.into(),
            Cursor {
                cursor: id,
                acked_at: Some(now),
            },
        );
        serde_json::to_vec(&cursors)
            .map_err(io::Error::from)
            .and_then(|bytes| super::write_private(&self.dir, FILE, &bytes))
            .map_err(io_error)?;
        self.cursors = cursors;
        Ok(id)
    }

    /// 2つ目の値は、読んだ向きに続きがあるか。
    pub fn read(&self, q: &Query) -> Result<(Vec<Post>, bool), BoardError> {
        self.log.read(q).map_err(io_error)
    }

    /// 本人以外が書いた、本人宛てか全員宛ての最新の id。無ければ 0。ファイルは読まない。
    pub fn latest(&self, name: &str) -> u64 {
        self.latest.get(name)
    }

    pub fn status(&self, name: &str, active: bool) -> AgentStatus {
        let Cursor { cursor, acked_at } = self.cursor(name);
        AgentStatus {
            name: name.into(),
            cursor,
            unread: self.others(name, cursor).count(),
            unread_truncated: cursor + 1 < self.log.oldest_id(),
            acked_at,
            active,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// テストごとの一時ディレクトリ。終了時に消す。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("agent-relay-state-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn open(dir: &TempDir) -> Board {
        Board::open(&dir.0, Limits::default()).unwrap()
    }

    fn new_post(body: &str, to: &[&str], thread: Option<u64>) -> NewPost {
        NewPost {
            body: body.into(),
            to: to.iter().map(|s| s.to_string()).collect(),
            thread,
        }
    }

    fn send(board: &mut Board, from: &str, new: NewPost, now: u64) -> Result<Post, BoardError> {
        let agents = ["muse", "duet", "dots"].map(String::from);
        board.post(from, new, &agents, now)
    }

    fn say(board: &mut Board, from: &str, now: u64) -> Result<Post, BoardError> {
        send(board, from, new_post("本文", &[], None), now)
    }

    fn fill(board: &mut Board, from: &str, n: usize, now: u64) {
        for _ in 0..n {
            say(board, from, now).unwrap();
        }
    }

    fn ids(unread: &Unread) -> Vec<u64> {
        unread.posts.iter().map(|p| p.post.id).collect()
    }

    fn invalid<T: std::fmt::Debug>(result: Result<T, BoardError>) {
        assert!(matches!(result, Err(BoardError::Invalid(_))), "{result:?}");
    }

    fn limited(result: Result<Post, BoardError>, retry_after: u64) {
        assert_eq!(result, Err(BoardError::RateLimited { retry_after }));
    }

    #[test]
    fn 読んでも既読位置は動かずackで進む() {
        let dir = TempDir::new("ack");
        let mut board = open(&dir);
        fill(&mut board, "muse", 2, 0);

        assert_eq!(ids(&board.unread("duet", 0, 50).unwrap()), [1, 2]);
        assert_eq!(ids(&board.unread("duet", 0, 50).unwrap()), [1, 2]);
        let first = board.unread("duet", 0, 1).unwrap();
        assert_eq!((ids(&first), first.more), (vec![1], true));
        board.ack("duet", 1, 10).unwrap();
        assert_eq!(ids(&board.unread("duet", 0, 50).unwrap()), [2]);
    }

    #[test]
    fn ackは後戻りせず再送も受け付ける() {
        let dir = TempDir::new("ack-again");
        let mut board = open(&dir);
        fill(&mut board, "muse", 2, 0);

        assert_eq!(board.ack("duet", 2, 10), Ok(2));
        assert_eq!(board.ack("duet", 1, 20), Ok(2));
        assert_eq!(board.ack("duet", 2, 30), Ok(2));
        assert_eq!(board.status("duet", true).acked_at, Some(10));
    }

    #[test]
    fn 最新より先のackは拒否する() {
        let dir = TempDir::new("ack-future");
        let mut board = open(&dir);
        fill(&mut board, "muse", 1, 0);

        invalid(board.ack("duet", 2, 10));
        assert_eq!(board.status("duet", true).cursor, 0);
    }

    #[test]
    fn 再起動しても既読位置が残る() {
        let dir = TempDir::new("reopen");
        let mut board = open(&dir);
        fill(&mut board, "muse", 2, 0);
        board.ack("duet", 1, 10).unwrap();
        drop(board);

        let board = open(&dir);
        let status = board.status("duet", true);
        assert_eq!((status.cursor, status.acked_at), (1, Some(10)));
        assert_eq!((status.unread, status.unread_truncated), (1, false));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let meta = std::fs::metadata(dir.0.join(FILE)).unwrap();
            assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn 壊れた既読位置では開かない() {
        let dir = TempDir::new("broken");
        fill(&mut open(&dir), "muse", 1, 0);
        for text in ["{", r#"{"duet":{"cursor":2,"acked_at":null}}"#] {
            std::fs::write(dir.0.join(FILE), text).unwrap();
            assert!(Board::open(&dir.0, Limits::default()).is_err(), "{text}");
        }
    }

    #[test]
    fn 自分の投稿は未読に出ない() {
        let dir = TempDir::new("own");
        let mut board = open(&dir);
        fill(&mut board, "muse", 1, 0);
        fill(&mut board, "duet", 1, 0);

        assert_eq!(ids(&board.unread("muse", 0, 50).unwrap()), [2]);
        assert_eq!(board.status("muse", true).unread, 1);
    }

    #[test]
    fn 宛先なしは全員宛てになる() {
        let dir = TempDir::new("for-me");
        let mut board = open(&dir);
        for to in [&[][..], &["duet", "duet"], &["dots"]] {
            send(&mut board, "muse", new_post("本文", to, None), 0).unwrap();
        }

        let unread = board.unread("duet", 0, 50).unwrap();
        let for_me: Vec<bool> = unread.posts.iter().map(|p| p.for_me).collect();
        assert_eq!(for_me, [true, true, false]);
        assert_eq!(unread.posts[1].post.to, ["duet"]);
    }

    #[test]
    fn afterより後の未読だけを返す() {
        let dir = TempDir::new("after");
        let mut board = open(&dir);
        fill(&mut board, "muse", 5, 0);
        board.ack("duet", 1, 10).unwrap();

        let unread = board.unread("duet", 3, 50).unwrap();
        assert_eq!(ids(&unread), [4, 5]);
        assert_eq!((unread.cursor, unread.more), (1, false));
    }

    #[test]
    fn 本文の上限はバイト数で決まる() {
        let dir = TempDir::new("size");
        let mut board = open(&dir);
        let ok = new_post(&"あ".repeat(5_461), &[], None);
        let over = new_post(&"あ".repeat(5_462), &[], None);

        assert!(send(&mut board, "muse", ok, 0).is_ok());
        assert_eq!(send(&mut board, "muse", over, 0), Err(BoardError::TooLarge));
    }

    #[test]
    fn 空白だけの本文を拒否する() {
        let dir = TempDir::new("blank");
        let mut board = open(&dir);
        for body in ["", " \n\t　"] {
            invalid(send(&mut board, "muse", new_post(body, &[], None), 0));
        }
        let unread = board.unread("duet", 0, 50).unwrap();
        assert_eq!((unread.me.as_str(), unread.latest_id), ("duet", 0));
    }

    #[test]
    fn 知らない宛先と存在しない話題を拒否する() {
        let dir = TempDir::new("unknown");
        let mut board = open(&dir);
        fill(&mut board, "muse", 1, 0);
        send(&mut board, "duet", new_post("返信", &[], Some(1)), 0).unwrap();

        invalid(send(
            &mut board,
            "muse",
            new_post("本文", &["nobody"], None),
            0,
        ));
        // 0、話題の先頭でない id、まだ無い id
        for thread in [0, 2, 3] {
            invalid(send(
                &mut board,
                "muse",
                new_post("本文", &[], Some(thread)),
                0,
            ));
        }
    }

    #[test]
    fn アーカイブ済みの話題に返信できる() {
        let dir = TempDir::new("archived");
        let limits = Limits {
            max_posts: 4,
            ..Limits::default()
        };
        let mut board = Board::open(&dir.0, limits).unwrap();
        fill(&mut board, "muse", 5, 0);
        assert!(board.unread("duet", 0, 50).unwrap().oldest_id > 1);
        assert!(board.status("duet", true).unread_truncated);

        let reply = send(&mut board, "duet", new_post("返信", &[], Some(1)), 0).unwrap();
        assert_eq!((reply.id, reply.thread), (6, 1));
    }

    #[test]
    fn 一時間30件で止まり時間が経てば戻る() {
        let dir = TempDir::new("hour");
        let mut board = open(&dir);
        fill(&mut board, "muse", 30, 0);

        limited(say(&mut board, "muse", 0), 3600);
        // 時計が戻っても桁あふれしない
        fill(&mut board, "duet", 30, 100);
        limited(say(&mut board, "duet", 0), 3700);
        assert_eq!(say(&mut board, "muse", 3600).map(|p| p.id), Ok(61));
    }

    #[test]
    fn 二十四時間100件で止まり再起動しても戻らない() {
        let dir = TempDir::new("day");
        let mut board = open(&dir);
        for hour in 0..4 {
            fill(&mut board, "muse", 25, hour * HOUR);
        }

        limited(say(&mut board, "muse", 14_400), DAY - 14_400);
        drop(board);
        let mut board = open(&dir);
        limited(say(&mut board, "muse", 14_400), DAY - 14_400);
        assert!(say(&mut board, "muse", DAY).is_ok());
    }

    #[test]
    fn 両方の上限に達したら長い方を待つ() {
        let dir = TempDir::new("both");
        let mut board = open(&dir);
        fill(&mut board, "muse", 30, 0);
        fill(&mut board, "muse", 30, HOUR);
        fill(&mut board, "muse", 10, 2 * HOUR);
        fill(&mut board, "muse", 30, 3 * HOUR);

        limited(say(&mut board, "muse", 3 * HOUR), DAY - 3 * HOUR);
    }

    #[test]
    fn 壊れたアーカイブの中身はエラーに載せない() {
        let dir = TempDir::new("io-message");
        let limits = Limits {
            max_posts: 4,
            ..Limits::default()
        };
        let mut board = Board::open(&dir.0, limits).unwrap();
        fill(&mut board, "muse", 5, 0);
        std::fs::write(dir.0.join("archive-1.jsonl"), "{\"id\":\"ひみつ\"}\n").unwrap();

        let q = Query {
            after: Some(0),
            before: None,
            thread: None,
            agent: None,
            limit: 50,
        };
        let Err(BoardError::Io(message)) = board.read(&q) else {
            panic!("読めてしまった");
        };
        assert!(!message.contains("ひみつ"), "{message}");
    }

    #[test]
    fn アーカイブをまたいで未読を漏れなく順に受け取れる() {
        let dir = TempDir::new("paging");
        let limits = Limits {
            max_posts: 4,
            ..Limits::default()
        };
        let mut board = Board::open(&dir.0, limits).unwrap();
        for i in 1..=14 {
            fill(&mut board, if i % 3 == 0 { "duet" } else { "muse" }, 1, 0);
        }
        let expected: Vec<u64> = (1..=14).filter(|i| i % 3 != 0).collect();
        assert!(board.unread("duet", 0, 1).unwrap().oldest_id > 8);

        let mut seen: Vec<u64> = Vec::new();
        while seen.len() < expected.len() {
            let page = board.unread("duet", 0, 2).unwrap();
            let got = ids(&page);
            assert!(!got.is_empty(), "{seen:?}");
            seen.extend(&got);
            assert_eq!(page.more, seen.len() < expected.len());
            board.ack("duet", got[got.len() - 1], 0).unwrap();
        }
        assert_eq!(seen, expected);
        assert!(board.unread("duet", 0, 2).unwrap().posts.is_empty());
    }

    #[test]
    fn 保持中の範囲の未読はアーカイブを開かない() {
        let dir = TempDir::new("retained");
        let limits = Limits {
            max_posts: 4,
            ..Limits::default()
        };
        let mut board = Board::open(&dir.0, limits).unwrap();
        fill(&mut board, "muse", 9, 0);
        for entry in std::fs::read_dir(&dir.0).unwrap() {
            let path = entry.unwrap().path();
            if path.to_string_lossy().contains("archive-") {
                std::fs::write(path, "壊れている\n").unwrap();
            }
        }
        let oldest = board.status("duet", true);
        assert!(oldest.unread_truncated);
        assert!(matches!(
            board.unread("duet", 0, 50),
            Err(BoardError::Io(_))
        ));

        let first = 10 - oldest.unread as u64;
        board.ack("duet", first - 1, 0).unwrap();
        let unread = board.unread("duet", 0, 50).unwrap();
        assert_eq!(ids(&unread), (first..=9).collect::<Vec<_>>());
    }

    #[test]
    fn 保存に失敗したら既読位置は変わらない() {
        let dir = TempDir::new("save-failed");
        let mut board = open(&dir);
        fill(&mut board, "muse", 2, 0);
        std::fs::create_dir(dir.0.join("cursors.json.tmp")).unwrap();
        let before = serde_json::to_value(board.unread("duet", 0, 50).unwrap()).unwrap();

        assert!(matches!(board.ack("duet", 2, 10), Err(BoardError::Io(_))));
        let after = serde_json::to_value(board.unread("duet", 0, 50).unwrap()).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn 開けないときのエラーに保存した値を載せない() {
        for file in ["posts.jsonl", FILE] {
            let dir = TempDir::new("open-message");
            fill(&mut open(&dir), "muse", 1, 0);
            std::fs::write(dir.0.join(file), "\"ひみつ\"\n").unwrap();

            let Err(e) = Board::open(&dir.0, Limits::default()) else {
                panic!("開けてしまった");
            };
            let message = e.to_string();
            assert!(!message.contains("ひみつ"), "{message}");
            assert!(message.contains(file), "{message}");
        }
    }

    #[test]
    fn 他のエージェントの上限には影響しない() {
        let dir = TempDir::new("others");
        let mut board = open(&dir);
        fill(&mut board, "muse", 30, 0);

        assert!(say(&mut board, "duet", 0).is_ok());
    }

    /// muse が本文 `body` を `n` 件投稿した掲示板。時刻は投稿の上限にかからないようにずらす。
    fn big(dir: &TempDir, max_posts: usize, body: &str, n: u64) -> Board {
        let limits = Limits {
            max_posts,
            ..Limits::default()
        };
        let mut board = Board::open(&dir.0, limits).unwrap();
        for i in 0..n {
            send(&mut board, "muse", new_post(body, &[], None), i * 200).unwrap();
        }
        board
    }

    /// 未読を1ページずつ `ack` して、受け取った id を順に返す。
    fn drain(board: &mut Board, max: usize) -> Vec<u64> {
        let mut seen = Vec::new();
        loop {
            let unread = board.unread_within("duet", 0, 200, max).unwrap();
            let size: usize = unread
                .posts
                .iter()
                .map(|p| serde_json::to_vec(p).unwrap().len())
                .sum();
            assert!(unread.posts.len() == 1 || size <= max);
            seen.extend(ids(&unread));
            board.ack("duet", *seen.last().unwrap(), 0).unwrap();
            if !unread.more {
                return seen;
            }
        }
    }

    #[test]
    fn 大きい投稿は件数に届かなくても区切る() {
        // 2つ目はアーカイブをまたぐ
        for (name, max_posts) in [("page", 100), ("page-archived", 8)] {
            let dir = TempDir::new(name);
            let mut board = big(&dir, max_posts, &"a".repeat(BODY_MAX), 40);

            let first = board.unread("duet", 0, 200).unwrap();
            assert!(first.more && first.posts.len() > 1);
            assert_eq!(ids(&first)[0], 1);
            assert_eq!(drain(&mut board, PAGE_BYTES), (1..=40).collect::<Vec<_>>());
        }
    }

    #[test]
    fn 膨らむ本文は膨らんだ大きさで数える() {
        let dir = TempDir::new("escaped");
        // JSON では1文字が6バイトになる
        let mut board = big(&dir, 100, &"\u{1}".repeat(BODY_MAX), 5);

        let unread = board.unread("duet", 0, 200).unwrap();
        assert_eq!((ids(&unread), unread.more), (vec![1, 2], true));
        assert_eq!(drain(&mut board, PAGE_BYTES), [1, 2, 3, 4, 5]);
    }

    #[test]
    fn 一件で上限を超えても返す() {
        let dir = TempDir::new("oversized");
        let mut board = big(&dir, 4, "本文", 9);

        let unread = board.unread_within("duet", 0, 200, 1).unwrap();
        assert_eq!((ids(&unread), unread.more), (vec![1], true));
        assert_eq!(drain(&mut board, 1), (1..=9).collect::<Vec<_>>());
    }

    #[test]
    fn 丁度limit件で終わるときはmoreが偽() {
        let dir = TempDir::new("exact");
        let mut board = big(&dir, 4, "本文", 9);
        // 後ろに自分の投稿しか残っていなければ、未読の続きはない
        fill(&mut board, "duet", 3, 0);

        let unread = board.unread("duet", 0, 9).unwrap();
        assert_eq!((unread.posts.len(), unread.more), (9, false));
        assert!(board.unread("duet", 0, 8).unwrap().more);
    }
}
