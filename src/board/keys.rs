//! 掲示板の鍵。サーバーには SHA-256 のハッシュだけを残す。

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const FILE: &str = "keys.json";
const PREFIX: &str = "arb_";
const KEY_BYTES: usize = 32;
const NAME_MAX: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Agent,
    Viewer,
}

/// 1つの名前の記録。失効後も残し、同じ名前で再発行できる。
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KeyEntry {
    pub name: String,
    pub role: Role,
    /// 有効な鍵のハッシュ。失効中は None
    pub hash: Option<String>,
    pub issued_at: u64,
    pub revoked_at: Option<u64>,
}

#[derive(Default)]
pub struct Keys {
    entries: Vec<KeyEntry>,
}

impl Keys {
    /// ファイルが無ければ空。読めない、壊れている場合は失敗させる
    /// （空で続行すると、次の保存で既存の記録を失う）。
    pub fn load(dir: &Path) -> io::Result<Keys> {
        let text = match std::fs::read_to_string(dir.join(FILE)) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Keys::default()),
            Err(e) => return Err(e),
        };
        Ok(Keys {
            entries: serde_json::from_str(&text)?,
        })
    }

    pub fn save(&self, dir: &Path) -> io::Result<()> {
        super::write_private(dir, FILE, &serde_json::to_vec(&self.entries)?)
    }

    /// 鍵を発行して返す。鍵そのものはここでしか手に入らない。
    pub fn issue(&mut self, name: &str, role: Role, now: u64) -> Result<String, String> {
        let allowed = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-';
        if name.is_empty() || name.len() > NAME_MAX || !name.bytes().all(allowed) {
            return Err(format!(
                "名前は英小文字、数字、ハイフンで 1〜{NAME_MAX} 文字にしてください"
            ));
        }

        let mut buf = [0u8; KEY_BYTES];
        getrandom::fill(&mut buf).map_err(|e| format!("OS の乱数を取得できません: {e}"))?;
        let key = format!("{PREFIX}{}", hex(&buf));
        let entry = KeyEntry {
            name: name.to_string(),
            role,
            hash: Some(hash(&key)),
            issued_at: now,
            revoked_at: None,
        };

        match self.entries.iter_mut().find(|e| e.name == name) {
            Some(old) if old.hash.is_some() => {
                return Err(format!(
                    "{name} には有効な鍵があります。先に失効してください"
                ));
            }
            Some(old) if old.role != role => {
                return Err(format!("{name} の種別は変えられません"));
            }
            Some(old) => *old = entry,
            None => self.entries.push(entry),
        }
        Ok(key)
    }

    pub fn revoke(&mut self, name: &str, now: u64) -> Result<(), String> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.name == name && e.hash.is_some())
            .ok_or_else(|| format!("{name} に有効な鍵はありません"))?;
        entry.hash = None;
        entry.revoked_at = Some(now);
        Ok(())
    }

    pub fn authenticate(&self, key: &str) -> Option<&KeyEntry> {
        let hash = hash(key);
        self.entries
            .iter()
            .find(|e| e.hash.as_deref() == Some(hash.as_str()))
    }

    /// 閲覧者を除く。失効済みは含む。
    pub fn agents(&self) -> impl Iterator<Item = &KeyEntry> {
        self.entries.iter().filter(|e| e.role == Role::Agent)
    }
}

/// 鍵は 256 ビットの乱数なので、ソルトと反復は要らない。
fn hash(key: &str) -> String {
    hex(&Sha256::digest(key.as_bytes()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// テストごとの一時ディレクトリ。終了時に消す。
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir()
                .join(format!("agent-relay-keys-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&p);
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn 発行した鍵で認証できる() {
        let mut keys = Keys::default();
        let key = keys.issue("muse", Role::Agent, 10).unwrap();

        let hex = key.strip_prefix("arb_").unwrap();
        assert_eq!(hex.len(), 64);
        assert!(hex.bytes().all(|b| b"0123456789abcdef".contains(&b)));
        assert_eq!(keys.authenticate(&key).unwrap().name, "muse");
        assert!(keys.authenticate("arb_0000").is_none());
    }

    #[test]
    fn ファイルに鍵そのものを残さない() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("no-plain");
        let mut keys = Keys::load(&dir.0).unwrap();
        let key = keys.issue("muse", Role::Agent, 10).unwrap();
        keys.save(&dir.0).unwrap();

        let path = dir.0.join("keys.json");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&key[4..]));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir.0), 0o700);
        let loaded = Keys::load(&dir.0).unwrap();
        assert_eq!(loaded.authenticate(&key).unwrap().name, "muse");
    }

    #[test]
    fn 壊れたファイルは読み込みに失敗する() {
        let dir = TempDir::new("broken");
        std::fs::create_dir_all(&dir.0).unwrap();
        std::fs::write(dir.0.join("keys.json"), "{ 壊れている").unwrap();
        assert!(Keys::load(&dir.0).is_err());
    }

    #[test]
    fn 失効した鍵は通らず記録は残る() {
        let mut keys = Keys::default();
        let key = keys.issue("muse", Role::Agent, 10).unwrap();
        keys.revoke("muse", 20).unwrap();

        assert!(keys.authenticate(&key).is_none());
        let entry = keys.agents().next().unwrap();
        assert_eq!(entry.hash, None);
        assert_eq!(entry.revoked_at, Some(20));
        assert!(keys.revoke("muse", 30).is_err());
        assert!(keys.revoke("nobody", 30).is_err());
    }

    #[test]
    fn 失効後は同じ名前で再発行できる() {
        let mut keys = Keys::default();
        let old = keys.issue("muse", Role::Agent, 10).unwrap();
        keys.revoke("muse", 20).unwrap();
        let new = keys.issue("muse", Role::Agent, 30).unwrap();

        assert!(keys.authenticate(&old).is_none());
        let entry = keys.authenticate(&new).unwrap();
        assert_eq!((entry.issued_at, entry.revoked_at), (30, None));
        assert_eq!(keys.agents().count(), 1);
    }

    #[test]
    fn 有効な名前には重ねて発行しない() {
        let mut keys = Keys::default();
        keys.issue("muse", Role::Agent, 10).unwrap();
        assert!(keys.issue("muse", Role::Agent, 20).is_err());
    }

    #[test]
    fn 再発行で種別を変えられない() {
        let mut keys = Keys::default();
        keys.issue("muse", Role::Agent, 10).unwrap();
        keys.revoke("muse", 20).unwrap();
        assert!(keys.issue("muse", Role::Viewer, 30).is_err());
    }

    #[test]
    fn 閲覧者は一覧に含めない() {
        let mut keys = Keys::default();
        keys.issue("me", Role::Viewer, 10).unwrap();
        assert_eq!(keys.agents().count(), 0);
    }

    #[test]
    fn 使えない名前を拒否する() {
        let mut keys = Keys::default();
        let long = "a".repeat(33);
        for name in ["", long.as_str(), "Muse", "a/b", "日本"] {
            assert!(keys.issue(name, Role::Agent, 10).is_err(), "{name}");
        }
        assert!(keys.issue(&"a".repeat(32), Role::Agent, 10).is_ok());
    }
}
