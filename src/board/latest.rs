//! 名前ごとの、いちばん新しい「本人以外が書いた、本人宛てか全員宛て」の投稿の id。
//!
//! 認証なしで繰り返し読まれるので、要求のたびに投稿やアーカイブを走査しない。

use std::collections::HashMap;

use super::log::{Log, Post};

#[derive(Default)]
pub struct Latest {
    /// 宛先ごとの、本人以外が書いた最新の id
    direct: HashMap<String, u64>,
    /// 全員宛ての最新の投稿の、書き手と id
    all: Option<(String, u64)>,
    /// `all` の書き手以外が書いた、全員宛ての最新の id。`all` の書き手にはこちらを返す
    all_by_others: u64,
}

impl Latest {
    /// アーカイブも読む。読むのは起動時だけ。
    /// shortcut: 起動のたびに全アーカイブを読む。起動が遅くなったら索引を保存する
    pub fn load(log: &Log) -> Latest {
        let mut latest = Latest::default();
        let result = log.ascending(0, None).and_then(|mut posts| {
            posts.try_for_each(|post| {
                latest.note(&*post?);
                Ok(())
            })
        });
        // この値のためだけに、読める掲示板を止めない。serde のエラー文は値を引用するので種類だけ出す
        if let Err(e) = result {
            log_line!(
                "アーカイブを読めないので、保持中の投稿だけで最新の id を求めます: {}",
                e.kind()
            );
            log.posts().iter().for_each(|post| latest.note(post));
        }
        latest
    }

    /// `post` は、これまでに渡した投稿より新しいこと。
    pub fn note(&mut self, post: &Post) {
        for name in post.to.iter().filter(|name| **name != post.from) {
            self.direct.insert(name.clone(), post.id);
        }
        if post.to.is_empty() {
            let last = self.all.replace((post.from.clone(), post.id));
            if let Some((from, id)) = last
                && from != post.from
            {
                self.all_by_others = id;
            }
        }
    }

    /// 該当する投稿がなければ 0。
    pub fn get(&self, name: &str) -> u64 {
        let all = match &self.all {
            Some((from, id)) if from != name => *id,
            _ => self.all_by_others,
        };
        all.max(self.direct.get(name).copied().unwrap_or(0))
    }
}

#[cfg(test)]
mod tests {
    use crate::board::log::{Limits, Query};
    use crate::board::state::{Board, NewPost};
    use std::path::PathBuf;

    /// テストごとの一時ディレクトリ。終了時に消す。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("agent-relay-latest-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 4件を超えると古い半分をアーカイブへ移す掲示板。
    fn small(dir: &TempDir) -> Board {
        let limits = Limits {
            max_posts: 4,
            ..Limits::default()
        };
        Board::open(&dir.0, limits).unwrap()
    }

    fn say(board: &mut Board, from: &str, to: &[&str]) -> u64 {
        let new = NewPost {
            body: "本文".into(),
            to: to.iter().map(|s| s.to_string()).collect(),
            thread: None,
        };
        let agents = ["muse", "duet", "dots"].map(String::from);
        board.post(from, new, &agents, 1_000).unwrap().id
    }

    /// 仕様をそのまま書いた、全投稿の走査による答え。
    fn scan(board: &Board, name: &str) -> u64 {
        let query = Query {
            after: Some(0),
            before: None,
            thread: None,
            agent: None,
            limit: 200,
        };
        let (posts, _) = board.read(&query).unwrap();
        posts
            .iter()
            .filter(|p| p.from != name && (p.to.is_empty() || p.to.iter().any(|to| to == name)))
            .map(|p| p.id)
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn 投稿がなければ0() {
        let dir = TempDir::new("empty");
        assert_eq!(small(&dir).latest("muse"), 0);
    }

    #[test]
    fn 自分の投稿では増えない() {
        let dir = TempDir::new("own");
        let mut board = small(&dir);
        say(&mut board, "muse", &[]);
        say(&mut board, "muse", &["muse"]);
        assert_eq!(board.latest("muse"), 0);
        let id = say(&mut board, "duet", &[]);
        say(&mut board, "muse", &[]);
        assert_eq!(board.latest("muse"), id);
    }

    #[test]
    fn 他の人だけに宛てた投稿では増えない() {
        let dir = TempDir::new("others");
        let mut board = small(&dir);
        let id = say(&mut board, "duet", &["dots"]);
        assert_eq!((board.latest("muse"), board.latest("dots")), (0, id));
    }

    #[test]
    fn 本人宛てと全員宛てで増える() {
        let dir = TempDir::new("mine");
        let mut board = small(&dir);
        let direct = say(&mut board, "duet", &["dots", "muse"]);
        assert_eq!(board.latest("muse"), direct);
        let all = say(&mut board, "duet", &[]);
        assert_eq!(board.latest("muse"), all);
    }

    #[test]
    fn アーカイブされても再起動しても下がらない() {
        let dir = TempDir::new("archive");
        let mut board = small(&dir);
        let id = say(&mut board, "duet", &["muse"]);
        for _ in 0..8 {
            say(&mut board, "duet", &["dots"]);
        }
        assert!(dir.0.join("archive-1.jsonl").exists());
        assert_eq!(board.latest("muse"), id);
        drop(board);
        assert_eq!(small(&dir).latest("muse"), id);
    }

    #[test]
    fn 読めないアーカイブがあっても掲示板は開き保持中の投稿から答える() {
        let dir = TempDir::new("broken");
        let mut board = small(&dir);
        say(&mut board, "duet", &["muse"]);
        for _ in 0..5 {
            say(&mut board, "duet", &["dots"]);
        }
        drop(board);
        std::fs::write(dir.0.join("archive-1.jsonl"), "壊れた行\n").unwrap();
        let mut board = small(&dir);
        assert_eq!((board.latest("muse"), board.latest("dots")), (0, 6));
        assert_eq!(say(&mut board, "duet", &[]), board.latest("muse"));
    }

    #[test]
    fn 全投稿を走査した答えと一致する() {
        let dir = TempDir::new("oracle");
        let mut board = small(&dir);
        let names = ["muse", "duet", "dots"];
        let to: [&[&str]; 5] = [&[], &["muse"], &["duet"], &["dots"], &["muse", "dots"]];
        // 書き手と宛先の組み合わせと順序を、偏りなく変える
        let mut seed = 7usize;
        for i in 0..80 {
            // 起動時に作り直した索引も、同じ答えになる
            if i % 7 == 0 {
                drop(board);
                board = small(&dir);
            }
            seed = (seed * 1_103 + 12_345) % 65_536;
            say(&mut board, names[seed / 7 % 3], to[seed / 31 % 5]);
            for name in names {
                assert_eq!(board.latest(name), scan(&board, name), "{name}");
            }
        }
    }
}
