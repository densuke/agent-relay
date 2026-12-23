//! 起動引数の解釈。

use crate::board::keys::Role;

pub const USAGE: &str = "使い方:
  agent-relay                                サーバーを起動する
  agent-relay board-key add <名前> [--viewer]  掲示板の鍵を発行する
  agent-relay board-key revoke <名前>         掲示板の鍵を失効する
  agent-relay --version | --help";

#[derive(Debug, PartialEq)]
pub enum Command {
    Serve,
    Version,
    Help,
    KeyAdd { name: String, role: Role },
    KeyRevoke { name: String },
}

/// 知らない引数は拒否する。打ち間違いでサーバーが起動しないように。
pub fn parse(args: &[String]) -> Result<Command, String> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    // `-` で始まる名前は指定漏れとみなす（`add --viewer` で鍵を作らない）
    let named = |name: &str| !name.starts_with('-');
    let add = |name: &str, role| Command::KeyAdd {
        name: name.to_string(),
        role,
    };
    match args[..] {
        [] => Ok(Command::Serve),
        ["--version"] => Ok(Command::Version),
        ["--help" | "-h"] => Ok(Command::Help),
        ["board-key", "add", name] if named(name) => Ok(add(name, Role::Agent)),
        ["board-key", "add", name, "--viewer"] if named(name) => Ok(add(name, Role::Viewer)),
        ["board-key", "revoke", name] if named(name) => Ok(Command::KeyRevoke {
            name: name.to_string(),
        }),
        _ => Err(format!("引数が正しくありません: {}", args.join(" "))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(args: &[&str]) -> Result<Command, String> {
        parse(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn 引数なしは起動() {
        assert_eq!(p(&[]), Ok(Command::Serve));
    }

    #[test]
    fn 版の表示では起動しない() {
        assert_eq!(p(&["--version"]), Ok(Command::Version));
    }

    #[test]
    fn 未知の引数は拒否する() {
        for args in [
            &["--verison"][..],
            &["board-key"],
            &["board-key", "add"],
            &["board-key", "add", "--viewer"],
            &["board-key", "add", "me", "--veiwer"],
            &["board-key", "revoke", "me", "extra"],
        ] {
            assert!(p(args).is_err(), "{args:?}");
        }
    }

    #[test]
    fn 閲覧者の鍵を指定できる() {
        assert_eq!(
            p(&["board-key", "add", "me", "--viewer"]),
            Ok(Command::KeyAdd {
                name: "me".into(),
                role: Role::Viewer
            })
        );
    }
}
