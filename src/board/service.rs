//! 掲示板の操作。権限の確認、引数の検証、エラーへの変換はここだけで行い、JSON API と MCP は呼ぶだけにする。

use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use serde_json::{Value, json};

use super::keys::{Keys, Role};
use super::log::{Limits, Query};
use super::state::{Board, BoardError, NewPost};

const LIMIT_DEFAULT: u64 = 50;
const LIMIT_MAX: u64 = 200;
/// ログに載せる失敗の説明の長さ。
const LOG_MESSAGE_MAX: usize = 200;

#[derive(Debug, PartialEq)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub retry_after: Option<u64>,
}

impl ApiError {
    pub(super) fn new(status: u16, code: &'static str, message: impl Into<String>) -> ApiError {
        ApiError {
            status,
            code,
            message: message.into(),
            retry_after: None,
        }
    }

    /// サーバー側の失敗（500 番台）をログに残す。HTTP と MCP が、応答を作るときに1回だけ呼ぶ。
    pub(super) fn log_server_error(&self) {
        if self.status >= 500 {
            let message = one_line(&self.message);
            log_line!("掲示板の処理に失敗: {} {message}", self.code);
        }
    }

    /// API と MCP で同じ形の本文にする。
    pub fn to_json(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(seconds) = self.retry_after {
            error["retry_after"] = json!(seconds);
        }
        json!({ "error": error })
    }
}

impl From<BoardError> for ApiError {
    fn from(e: BoardError) -> ApiError {
        match e {
            BoardError::Invalid(message) => invalid(message),
            BoardError::TooLarge => ApiError::new(413, "too_large", "本文が大きすぎます"),
            BoardError::RateLimited { retry_after } => ApiError {
                retry_after: Some(retry_after),
                ..ApiError::new(429, "rate_limited", "投稿の上限に達しました")
            },
            BoardError::Io(message) => ApiError::new(500, "storage", message),
        }
    }
}

#[derive(Debug)]
pub struct Caller {
    pub name: String,
    pub role: Role,
}

pub struct Service {
    /// 開けなかった掲示板は None。以後の操作はすべて 503
    state: Option<(Keys, Mutex<Board>)>,
}

impl Service {
    pub fn open(dir: &Path) -> Service {
        // keys.json の serde のエラー文は読んだ値を引用するので、種類だけを出す
        let state = Keys::load(dir)
            .map_err(|e| format!("keys.json: {}", e.kind()))
            .and_then(|keys| {
                let board = Board::open(dir, Limits::default()).map_err(|e| e.to_string())?;
                Ok((keys, Mutex::new(board)))
            })
            .inspect_err(|e| eprintln!("掲示板を開けないので停止します: {e}"))
            .ok();
        Service { state }
    }

    fn state(&self) -> Result<&(Keys, Mutex<Board>), ApiError> {
        self.state
            .as_ref()
            .ok_or_else(|| ApiError::new(503, "unavailable", "掲示板は停止しています"))
    }

    pub fn authenticate(&self, key: &str) -> Result<Caller, ApiError> {
        let (keys, _) = self.state()?;
        let entry = keys
            .authenticate(key)
            .ok_or_else(|| ApiError::new(401, "unauthorized", "鍵がないか、無効です"))?;
        Ok(Caller {
            name: entry.name.clone(),
            role: entry.role,
        })
    }

    pub fn post(&self, c: &Caller, args: &Value, now: u64) -> Result<Value, ApiError> {
        let (keys, board) = self.state()?;
        agent_only(c)?;
        object(args)?;
        let body = string(args, "body")?.ok_or_else(|| invalid("body は必須です"))?;
        let to = match args.get("to") {
            None | Some(Value::Null) => Vec::new(),
            Some(v) => v
                .as_array()
                .and_then(|a| a.iter().map(|n| n.as_str().map(String::from)).collect())
                .ok_or_else(|| invalid("to は文字列の配列にしてください"))?,
        };
        let new = NewPost {
            body,
            to,
            thread: uint(args, "thread")?,
        };
        let active: Vec<String> = keys
            .agents()
            .filter(|e| e.hash.is_some())
            .map(|e| e.name.clone())
            .collect();
        Ok(json!(lock(board).post(&c.name, new, &active, now)?))
    }

    pub fn unread(&self, c: &Caller, args: &Value) -> Result<Value, ApiError> {
        let (_, board) = self.state()?;
        agent_only(c)?;
        object(args)?;
        let after = uint(args, "after")?.unwrap_or(0);
        let limit = limit(args)?;
        Ok(json!(lock(board).unread(&c.name, after, limit)?))
    }

    pub fn ack(&self, c: &Caller, args: &Value, now: u64) -> Result<Value, ApiError> {
        let (_, board) = self.state()?;
        agent_only(c)?;
        object(args)?;
        let id = uint(args, "id")?.ok_or_else(|| invalid("id は必須です"))?;
        Ok(json!({ "cursor": lock(board).ack(&c.name, id, now)? }))
    }

    pub fn read(&self, _: &Caller, args: &Value) -> Result<Value, ApiError> {
        let (_, board) = self.state()?;
        object(args)?;
        let query = Query {
            after: uint(args, "after")?,
            before: uint(args, "before")?,
            thread: uint(args, "thread")?,
            agent: string(args, "agent")?,
            limit: limit(args)?,
        };
        let (posts, more) = lock(board).read(&query)?;
        Ok(json!({ "posts": posts, "more": more }))
    }

    /// 鍵なしで呼べる。発行したことのないエージェントの名前には 0 を返す。
    pub fn latest(&self, args: &Value) -> Result<Value, ApiError> {
        let (keys, board) = self.state()?;
        let name = string(args, "for")?.ok_or_else(|| invalid("for は必須です"))?;
        let known = keys.agents().any(|e| e.name == name);
        Ok(json!(if known { lock(board).latest(&name) } else { 0 }))
    }

    pub fn agents(&self) -> Result<Value, ApiError> {
        let (keys, board) = self.state()?;
        let board = lock(board);
        let agents: Vec<_> = keys
            .agents()
            .map(|e| board.status(&e.name, e.hash.is_some()))
            .collect();
        Ok(json!({ "agents": agents }))
    }
}

/// ログを1行に保つため、制御文字を落として切り詰める。日本語は残す。
fn one_line(message: &str) -> String {
    message
        .chars()
        .filter(|c| !c.is_control())
        .take(LOG_MESSAGE_MAX)
        .collect()
}

/// 毒されたロックでも掲示板は止めない。状態は保存に成功してから差し替えている。
fn lock(board: &Mutex<Board>) -> MutexGuard<'_, Board> {
    board.lock().unwrap_or_else(|e| e.into_inner())
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::new(400, "invalid", message)
}

fn agent_only(c: &Caller) -> Result<(), ApiError> {
    match c.role {
        Role::Agent => Ok(()),
        Role::Viewer => Err(ApiError::new(
            403,
            "forbidden",
            "閲覧者の鍵ではこの操作はできません",
        )),
    }
}

/// 引数はオブジェクトか、省略（null）。
fn object(args: &Value) -> Result<(), ApiError> {
    if args.is_object() || args.is_null() {
        Ok(())
    } else {
        Err(invalid("引数は JSON のオブジェクトにしてください"))
    }
}

fn uint(args: &Value, key: &str) -> Result<Option<u64>, ApiError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| invalid(format!("{key} は 0 以上の整数にしてください"))),
    }
}

fn string(args: &Value, key: &str) -> Result<Option<String>, ApiError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(invalid(format!("{key} は文字列にしてください"))),
    }
}

fn limit(args: &Value) -> Result<usize, ApiError> {
    let limit = uint(args, "limit")?.unwrap_or(LIMIT_DEFAULT);
    if (1..=LIMIT_MAX).contains(&limit) {
        Ok(limit as usize)
    } else {
        Err(invalid(format!("limit は 1〜{LIMIT_MAX} にしてください")))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;

    /// 鍵を発行済みの掲示板。終了時にディレクトリを消す。
    pub(crate) struct Fixture {
        pub(crate) dir: PathBuf,
        pub(crate) svc: Service,
        keys: Vec<(&'static str, String)>,
    }

    impl Fixture {
        /// muse と duet はエージェント、me は閲覧者、gone は失効済みのエージェント。
        pub(crate) fn new(name: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("agent-relay-service-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let mut keys = Keys::default();
            let issued = [
                ("muse", Role::Agent),
                ("duet", Role::Agent),
                ("me", Role::Viewer),
                ("gone", Role::Agent),
            ]
            .map(|(name, role)| (name, keys.issue(name, role, 0).unwrap()))
            .to_vec();
            keys.revoke("gone", 1).unwrap();
            keys.save(&dir).unwrap();
            Self {
                svc: Service::open(&dir),
                dir,
                keys: issued,
            }
        }

        pub(crate) fn key(&self, name: &str) -> &str {
            &self.keys.iter().find(|(n, _)| *n == name).unwrap().1
        }

        pub(crate) fn caller(&self, name: &str) -> Caller {
            self.svc.authenticate(self.key(name)).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn status<T: std::fmt::Debug>(result: Result<T, ApiError>) -> (u16, &'static str) {
        let e = result.expect_err("エラーになるはず");
        (e.status, e.code)
    }

    #[test]
    fn 投稿者は鍵の持ち主になる() {
        let f = Fixture::new("from");
        let args = json!({"body": "本文", "from": "other", "to": null, "thread": null});
        let post = f.svc.post(&f.caller("muse"), &args, 10).unwrap();
        assert_eq!(post["from"], "muse");
        assert_eq!(post["at"], 10);
    }

    #[test]
    fn 無い鍵と失効した鍵は401() {
        let f = Fixture::new("unauthorized");
        for key in ["", "arb_0000", f.key("gone")] {
            assert_eq!(status(f.svc.authenticate(key)), (401, "unauthorized"));
        }
    }

    #[test]
    fn 閲覧者は読めるが書けない() {
        let f = Fixture::new("viewer");
        let me = f.caller("me");
        assert!(f.svc.read(&me, &Value::Null).is_ok());
        assert!(f.svc.agents().is_ok());

        let forbidden = (403, "forbidden");
        assert_eq!(status(f.svc.post(&me, &json!({}), 0)), forbidden);
        assert_eq!(status(f.svc.unread(&me, &json!({}))), forbidden);
        assert_eq!(status(f.svc.ack(&me, &json!({}), 0)), forbidden);
    }

    #[test]
    fn 閲覧者は一覧にも宛先にもならない() {
        let f = Fixture::new("viewer-list");
        let agents = f.svc.agents().unwrap();
        let listed: Vec<(&str, bool)> = agents["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["name"].as_str().unwrap(), a["active"].as_bool().unwrap()))
            .collect();
        assert_eq!(listed, [("muse", true), ("duet", true), ("gone", false)]);

        let muse = f.caller("muse");
        for to in ["me", "gone"] {
            let args = json!({"body": "本文", "to": [to]});
            assert_eq!(
                status(f.svc.post(&muse, &args, 0)),
                (400, "invalid"),
                "{to}"
            );
        }
    }

    #[test]
    fn 未読をackして過去を読める() {
        let f = Fixture::new("flow");
        let (muse, duet) = (f.caller("muse"), f.caller("duet"));
        for _ in 0..3 {
            f.svc.post(&muse, &json!({"body": "本文"}), 0).unwrap();
        }

        let unread = f.svc.unread(&duet, &json!({"limit": 2})).unwrap();
        assert_eq!(
            (&unread["more"], &unread["cursor"]),
            (&json!(true), &json!(0))
        );
        assert_eq!(
            f.svc.ack(&duet, &json!({"id": 2}), 5),
            Ok(json!({"cursor": 2}))
        );

        let ids = |args: Value| -> Vec<u64> {
            let read = f.svc.read(&duet, &args).unwrap();
            let posts = read["posts"].as_array().unwrap();
            posts.iter().map(|p| p["id"].as_u64().unwrap()).collect()
        };
        // after を省くと新しい側、指定すると古い側から返る
        assert_eq!(ids(json!({"limit": 1})), [3]);
        assert_eq!(ids(json!({"limit": 1, "after": 0})), [1]);
        assert_eq!(ids(json!({"agent": "duet"})), [0u64; 0]);
    }

    #[test]
    fn 壊れたデータでは503になり書き込まない() {
        let f = Fixture::new("broken");
        let muse = f.caller("muse");
        for _ in 0..3 {
            f.svc.post(&muse, &json!({"body": "本文"}), 0).unwrap();
        }
        let path = f.dir.join("posts.jsonl");
        let text = std::fs::read_to_string(&path).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines[1] = "壊れている";
        let broken = lines.join("\n") + "\n";
        std::fs::write(&path, &broken).unwrap();

        let svc = Service::open(&f.dir);
        let unavailable = (503, "unavailable");
        for key in [f.key("muse"), "arb_0000"] {
            assert_eq!(status(svc.authenticate(key)), unavailable);
        }
        assert_eq!(
            status(svc.post(&muse, &json!({"body": "x"}), 0)),
            unavailable
        );
        assert_eq!(status(svc.ack(&muse, &json!({"id": 1}), 0)), unavailable);
        assert_eq!(status(svc.agents()), unavailable);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn 壊れた鍵ファイルでは503になり書き換えない() {
        let f = Fixture::new("broken-keys");
        let path = f.dir.join("keys.json");
        std::fs::write(&path, "{ 壊れている").unwrap();

        let svc = Service::open(&f.dir);
        assert_eq!(
            status(svc.authenticate(f.key("muse"))),
            (503, "unavailable")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ 壊れている");
    }

    #[test]
    fn limitの範囲外を拒否する() {
        let f = Fixture::new("limit");
        let duet = f.caller("duet");
        let invalid = (400, "invalid");
        for limit in [json!(0), json!(201), json!("abc"), json!("5"), json!(1.5)] {
            let args = json!({ "limit": limit });
            assert_eq!(status(f.svc.unread(&duet, &args)), invalid, "{args}");
            assert_eq!(status(f.svc.read(&duet, &args)), invalid, "{args}");
        }
        assert_eq!(status(f.svc.read(&duet, &json!({"after": -1}))), invalid);
        assert!(
            f.svc
                .read(&duet, &json!({"limit": 200, "after": null}))
                .is_ok()
        );
    }

    #[test]
    fn 型の違う引数を拒否する() {
        let f = Fixture::new("types");
        let muse = f.caller("muse");
        let invalid = (400, "invalid");
        for args in [
            json!(null),
            json!([]),
            json!({"body": 1}),
            json!({"body": "x", "to": "duet"}),
            json!({"body": "x", "to": [1]}),
            json!({"body": "x", "thread": "1"}),
        ] {
            assert_eq!(status(f.svc.post(&muse, &args, 0)), invalid, "{args}");
        }
        assert_eq!(status(f.svc.ack(&muse, &json!({}), 0)), invalid);
        assert_eq!(status(f.svc.read(&muse, &json!({"agent": 1}))), invalid);
        assert_eq!(status(f.svc.read(&muse, &json!("x"))), invalid);
    }

    #[test]
    fn ログの説明は1行にして日本語を残す() {
        assert_eq!(one_line("壊れた\r\nデータ\u{1b}"), "壊れたデータ");
        assert_eq!(one_line(&"あ".repeat(500)).chars().count(), 200);
    }
}
