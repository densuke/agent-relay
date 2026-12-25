//! `/board` の経路、認証、エラー応答。操作は `Service` に任せる。

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    Router,
    extract::{DefaultBodyLimit, FromRequest, Query, Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};

use super::keys::Role;
use super::mcp;
use super::service::{ApiError, Caller, Service};
use crate::mcp::Outcome;

/// リクエスト本文の上限（バイト）。掲示板の経路だけに掛ける。
const REQUEST_MAX: usize = 64 * 1024;
/// 監査画面の保護。投稿が万一 HTML として解釈されても、実行も送信もできないようにする。
const UI_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
    base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
/// ログに載せる経路の長さ。
const LOG_PATH_MAX: usize = 100;

#[derive(Clone)]
struct BoardState {
    svc: Arc<Service>,
    allowed_origins: Arc<Vec<String>>,
}

/// `/board` 以下はすべて `handle` で受ける。知らない経路やメソッドにも同じ順の確認を掛けるため。
pub fn router(svc: Arc<Service>, allowed_origins: Arc<Vec<String>>) -> Router {
    Router::new()
        .route("/board", any(handle))
        .route("/board/", any(handle))
        .route("/board/{*path}", any(handle))
        .layer(DefaultBodyLimit::max(REQUEST_MAX))
        .with_state(BoardState {
            svc,
            allowed_origins,
        })
}

/// Origin、認証、大きさと解析の順に確かめる。認証できない相手の本文は読まない。
async fn handle(State(state): State<BoardState>, request: Request) -> Response {
    if !crate::origin_permitted(request.headers(), &state.allowed_origins) {
        return error(403, "forbidden", "Origin が許可されていません");
    }
    // 画面の枠は投稿を含まないので鍵なしで返す。掲示板を開けなくても返して、理由を画面に出させる
    if let Some((content_type, file)) = ui(request.uri().path()) {
        if request.method() != Method::GET {
            return failure(&method_not_allowed());
        }
        let headers = [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_SECURITY_POLICY, UI_CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-cache"),
        ];
        return (headers, file).into_response();
    }
    if request.uri().path() == "/board/latest" {
        return latest(state.svc, request)
            .await
            .unwrap_or_else(|e| failure(&e));
    }
    // メモリ上の照合だけで、ファイルもロックも触らないのでそのまま呼ぶ。
    // 鍵がなくても呼ぶのは、開けなかった掲示板を 503 にするため
    let caller = match state.svc.authenticate(bearer(request.headers())) {
        Ok(caller) => caller,
        Err(e) => {
            if e.status == 401 {
                let path = printable(request.uri().path());
                log_line!("掲示板の認証に失敗: {path}");
            }
            return failure(&e);
        }
    };
    dispatch(state.svc, caller, request)
        .await
        .unwrap_or_else(|e| failure(&e))
}

/// 新着の有無だけを知るための口。鍵を渡せないスクリプトが繰り返し読むので、鍵なしで返す。
async fn latest(svc: Arc<Service>, request: Request) -> Result<Response, ApiError> {
    if request.method() != Method::GET {
        return Err(method_not_allowed());
    }
    let args = query(request.uri())?;
    let mut response = blocking(StatusCode::OK, move || svc.latest(&args)).await;
    // 途中のキャッシュが古い値を返すと、新着に気づけない
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

async fn dispatch(svc: Arc<Service>, c: Caller, request: Request) -> Result<Response, ApiError> {
    let method = request.method().clone();
    let ok = StatusCode::OK;
    Ok(match (request.uri().path(), method) {
        ("/board/posts", Method::GET) => {
            let args = query(request.uri())?;
            blocking(ok, move || svc.read(&c, &args)).await
        }
        ("/board/posts", Method::POST) => {
            let args = parse(&body(request).await?)?;
            blocking(StatusCode::CREATED, move || {
                svc.post(&c, &args, crate::now_secs())
            })
            .await
        }
        ("/board/unread", Method::GET) => {
            let args = query(request.uri())?;
            blocking(ok, move || svc.unread(&c, &args)).await
        }
        ("/board/ack", Method::POST) => {
            let args = parse(&body(request).await?)?;
            blocking(ok, move || svc.ack(&c, &args, crate::now_secs())).await
        }
        ("/board/agents", Method::GET) => blocking(ok, move || svc.agents()).await,
        ("/board/mcp", Method::POST) => {
            if c.role == Role::Viewer {
                return Err(ApiError::new(
                    403,
                    "forbidden",
                    "閲覧者の鍵では MCP を使えません",
                ));
            }
            let raw = body(request).await?;
            // 壊れた JSON は他の経路と同じ 400 にする
            parse(&raw)?;
            run_mcp(svc, c, raw).await
        }
        ("/board/posts" | "/board/unread" | "/board/ack" | "/board/agents" | "/board/mcp", _) => {
            return Err(method_not_allowed());
        }
        _ => return Err(ApiError::new(404, "not_found", "その経路はありません")),
    })
}

/// 監査画面のファイル。バイナリに埋め込む。
fn ui(path: &str) -> Option<(&'static str, &'static str)> {
    Some(match path {
        "/board/ui" => ("text/html; charset=utf-8", include_str!("ui/index.html")),
        "/board/ui/app.js" => ("text/javascript; charset=utf-8", include_str!("ui/app.js")),
        "/board/ui/style.css" => ("text/css; charset=utf-8", include_str!("ui/style.css")),
        _ => return None,
    })
}

fn method_not_allowed() -> ApiError {
    ApiError::new(405, "method_not_allowed", "このメソッドは使えません")
}

/// `Authorization: Bearer <鍵>` の鍵。無ければ空（どの鍵にも一致しない）。
fn bearer(headers: &HeaderMap) -> &str {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map_or("", |(_, key)| key.trim())
}

/// クエリを `Service` の引数にする。整数の項目は読めれば数値に、読めなければ文字列のまま渡して
/// `Service` に 400 を返させる。
fn query(uri: &Uri) -> Result<Value, ApiError> {
    let Query(pairs) = Query::<HashMap<String, String>>::try_from_uri(uri)
        .map_err(|_| ApiError::new(400, "invalid", "クエリを解釈できません"))?;
    Ok(pairs
        .into_iter()
        .map(|(key, value)| {
            let number = match key.as_str() {
                "after" | "before" | "thread" | "limit" => value.parse::<u64>().ok(),
                _ => None,
            };
            let value = number.map_or_else(|| json!(value), |n| json!(n));
            (key, value)
        })
        .collect::<serde_json::Map<_, _>>()
        .into())
}

async fn body(request: Request) -> Result<String, ApiError> {
    String::from_request(request, &()).await.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(413, "too_large", "リクエストが大きすぎます")
        } else {
            ApiError::new(400, "invalid", "本文を読めません")
        }
    })
}

fn parse(raw: &str) -> Result<Value, ApiError> {
    serde_json::from_str(raw)
        .map_err(|_| ApiError::new(400, "invalid", "本文を JSON として解釈できません"))
}

/// ファイルを触る操作は、非同期のスレッドを塞がないように逃がす。
async fn blocking(
    status: StatusCode,
    work: impl FnOnce() -> Result<Value, ApiError> + Send + 'static,
) -> Response {
    match tokio::task::spawn_blocking(work).await {
        Ok(Ok(value)) => reply(status, value.to_string()),
        Ok(Err(e)) => failure(&e),
        Err(_) => internal(),
    }
}

async fn run_mcp(svc: Arc<Service>, c: Caller, raw: String) -> Response {
    let work = move || mcp::handle(&svc, &c, &raw, crate::now_secs());
    match tokio::task::spawn_blocking(work).await {
        Ok(Outcome::Reply(json)) => reply(StatusCode::OK, json),
        Ok(Outcome::Accepted) => StatusCode::ACCEPTED.into_response(),
        Err(_) => internal(),
    }
}

fn reply(status: StatusCode, json: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], json).into_response()
}

fn failure(e: &ApiError) -> Response {
    let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    e.log_server_error();
    let mut response = reply(status, e.to_json().to_string());
    if let Some(seconds) = e.retry_after {
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, seconds.into());
    }
    response
}

fn error(status: u16, code: &'static str, message: &str) -> Response {
    failure(&ApiError::new(status, code, message))
}

fn internal() -> Response {
    error(500, "internal", "処理に失敗しました")
}

/// ログの行を偽装されないように、表示できる ASCII だけを残して切り詰める。
fn printable(path: &str) -> String {
    path.chars()
        .filter(char::is_ascii_graphic)
        .take(LOG_PATH_MAX)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::board::keys::Keys;
    use crate::board::service::tests::Fixture;
    use crate::{AppState, build_app, bus::Bus};
    use axum::body::Body;
    use std::sync::Mutex;
    use tower::ServiceExt;

    fn app(svc: Option<Arc<Service>>) -> Router {
        let state = AppState {
            bus: Arc::new(Mutex::new(Bus::with_join_secret(None))),
            store: Arc::new(None),
            allowed_origins: Arc::new(vec!["https://allowed.example".into()]),
        };
        build_app(state, svc)
    }

    /// 掲示板を開き直した `Router`。
    fn board(f: &Fixture) -> Router {
        app(Some(Arc::new(Service::open(&f.dir))))
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: impl Into<Body>,
    ) -> (u16, HeaderMap, Value) {
        let mut req = axum::http::Request::builder().method(method).uri(uri);
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let res = app
            .clone()
            .oneshot(req.body(body.into()).unwrap())
            .await
            .unwrap();
        let (parts, body) = res.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        // 本文が JSON でなければ、文字列のまま返して違いが分かるようにする
        let text = String::from_utf8_lossy(&bytes);
        let value = serde_json::from_str(&text).unwrap_or_else(|_| json!(text));
        (parts.status.as_u16(), parts.headers, value)
    }

    /// `who` の鍵を付けて送る。
    async fn call(
        app: &Router,
        f: &Fixture,
        who: &str,
        method: &str,
        uri: &str,
        body: &str,
    ) -> (u16, Value) {
        let auth = format!("Bearer {}", f.key(who));
        let headers = [("authorization", auth.as_str())];
        let (status, _, value) = send(app, method, uri, &headers, body.to_string()).await;
        (status, value)
    }

    /// JSON の後ろを空白で埋めて `len` バイトにする。
    fn pad(json: &str, len: usize) -> String {
        format!("{json}{}", " ".repeat(len - json.len()))
    }

    const ROUTES: [(&str, &str); 8] = [
        ("POST", "/board/posts"),
        ("GET", "/board/posts"),
        ("GET", "/board/unread"),
        ("POST", "/board/ack"),
        ("GET", "/board/agents"),
        ("POST", "/board/mcp"),
        ("GET", "/board/nothing"),
        ("GET", "/board"),
    ];

    #[tokio::test]
    async fn 鍵がない_違う_失効済みは401() {
        let f = Fixture::new("http-unauthorized");
        let app = board(&f);
        let gone = format!("Bearer {}", f.key("gone"));
        let basic = format!("Basic {}", f.key("muse"));
        for (method, uri) in ROUTES.into_iter().chain([("DELETE", "/board/posts")]) {
            for auth in [None, Some("Bearer arb_0000"), Some(&*gone), Some(&*basic)] {
                let headers: Vec<_> = auth.map(|a| ("authorization", a)).into_iter().collect();
                let (status, _, body) = send(&app, method, uri, &headers, "").await;
                assert_eq!(status, 401, "{method} {uri} {auth:?}");
                assert_eq!(body["error"]["code"], "unauthorized", "{body}");
            }
        }
        // 認証の前に本文は読まない
        let (status, _, _) = send(&app, "POST", "/board/posts", &[], "x".repeat(70_000)).await;
        assert_eq!(status, 401);
    }

    #[tokio::test]
    async fn schemeの大文字小文字は区別しない() {
        let f = Fixture::new("http-scheme");
        let auth = format!("bEaReR {}", f.key("muse"));
        let headers = [("authorization", auth.as_str())];
        let (status, _, _) = send(&board(&f), "GET", "/board/posts", &headers, "").await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn urlの鍵は受け付けない() {
        let f = Fixture::new("http-query-key");
        let uri = format!("/board/posts?key={}", f.key("muse"));
        let (status, _, _) = send(&board(&f), "GET", &uri, &[], "").await;
        assert_eq!(status, 401);
    }

    #[tokio::test]
    async fn 投稿は201で投稿全体を返す() {
        let f = Fixture::new("http-post");
        let app = board(&f);
        let body = r#"{"body":"本文","to":["duet"],"from":"other"}"#;
        let (status, post) = call(&app, &f, "muse", "POST", "/board/posts", body).await;
        assert_eq!(status, 201, "{post}");
        assert_eq!(
            (&post["id"], &post["from"], &post["thread"], &post["body"]),
            (&json!(1), &json!("muse"), &json!(1), &json!("本文"))
        );
        assert_eq!(post["to"], json!(["duet"]));
    }

    #[tokio::test]
    async fn 未読とackと読み直しが通る() {
        let f = Fixture::new("http-flow");
        let app = board(&f);
        let body = r#"{"body":"やあ"}"#;
        call(&app, &f, "muse", "POST", "/board/posts", body).await;

        let (status, unread) = call(&app, &f, "duet", "GET", "/board/unread?limit=1", "").await;
        assert_eq!((status, &unread["posts"][0]["id"]), (200, &json!(1)));
        let (status, acked) = call(&app, &f, "duet", "POST", "/board/ack", r#"{"id":1}"#).await;
        assert_eq!((status, acked), (200, json!({"cursor": 1})));
        let (_, unread) = call(&app, &f, "duet", "GET", "/board/unread?after=0", "").await;
        assert_eq!(unread["posts"], json!([]));

        let uri = "/board/posts?agent=muse&after=0&thread=1&before=2";
        let (status, read) = call(&app, &f, "me", "GET", uri, "").await;
        assert_eq!((status, &read["posts"][0]["id"]), (200, &json!(1)));
        // agent は数字だけでも文字列のまま
        let (status, read) = call(&app, &f, "me", "GET", "/board/posts?agent=123", "").await;
        assert_eq!((status, read), (200, json!({"posts": [], "more": false})));
        let (status, agents) = call(&app, &f, "me", "GET", "/board/agents", "").await;
        assert_eq!(
            (status, &agents["agents"][0]["name"]),
            (200, &json!("muse"))
        );
    }

    #[tokio::test]
    async fn 不正なクエリはjsonの400() {
        let f = Fixture::new("http-query");
        let app = board(&f);
        for path in ["/board/posts", "/board/unread"] {
            for query in ["limit=0", "limit=abc", "after=-1", "limit="] {
                let uri = format!("{path}?{query}");
                let (status, body) = call(&app, &f, "muse", "GET", &uri, "").await;
                assert_eq!(status, 400, "{uri}");
                assert_eq!(body["error"]["code"], "invalid", "{uri} {body}");
            }
        }
    }

    #[tokio::test]
    async fn 壊れた本文はjsonの400() {
        let f = Fixture::new("http-bad-body");
        let app = board(&f);
        for uri in ["/board/posts", "/board/ack"] {
            for body in ["", "{", "[1]"] {
                let (status, value) = call(&app, &f, "muse", "POST", uri, body).await;
                assert_eq!(status, 400, "{uri} {body}");
                assert_eq!(value["error"]["code"], "invalid", "{value}");
            }
        }
    }

    #[tokio::test]
    async fn 知らない経路は404で違うメソッドは405() {
        let f = Fixture::new("http-routes");
        let app = board(&f);
        for uri in ["/board", "/board/", "/board/nothing", "/board/posts/"] {
            let (status, body) = call(&app, &f, "muse", "GET", uri, "").await;
            assert_eq!(status, 404, "{uri}");
            assert_eq!(body["error"]["code"], "not_found", "{uri} {body}");
        }
        for (method, uri) in [
            ("DELETE", "/board/posts"),
            ("POST", "/board/unread"),
            ("GET", "/board/ack"),
            ("POST", "/board/agents"),
            ("GET", "/board/mcp"),
        ] {
            let (status, body) = call(&app, &f, "muse", method, uri, "").await;
            assert_eq!(status, 405, "{method} {uri}");
            assert_eq!(body["error"]["code"], "method_not_allowed", "{body}");
        }
        // 掲示板の外の 404 は変えない
        for uri in ["/boardx", "/nope"] {
            let (status, _, body) = send(&app, "GET", uri, &[], "").await;
            assert_eq!((status, body), (404, json!("")), "{uri}");
        }
    }

    #[tokio::test]
    async fn 大きすぎる要求はjsonの413() {
        let f = Fixture::new("http-large");
        let app = board(&f);
        for uri in ["/board/posts", "/board/ack", "/board/mcp"] {
            let body = "x".repeat(65_537);
            let (status, value) = call(&app, &f, "muse", "POST", uri, &body).await;
            assert_eq!(status, 413, "{uri}");
            assert_eq!(value["error"]["code"], "too_large", "{value}");
        }
        let body = pad(r#"{"body":"x"}"#, 65_536);
        let (status, value) = call(&app, &f, "muse", "POST", "/board/posts", &body).await;
        assert_eq!(status, 201, "{value}");
        // 上限は掲示板だけ
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let (status, _, _) = send(&app, "POST", "/mcp", &[], pad(ping, 70_000)).await;
        assert_eq!(status, 200);
    }

    #[tokio::test]
    async fn 件数超過は429でretry_afterが付く() {
        let f = Fixture::new("http-rate");
        let app = board(&f);
        let auth = format!("Bearer {}", f.key("muse"));
        let headers = [("authorization", auth.as_str())];
        let body = r#"{"body":"x"}"#;
        for _ in 0..30 {
            let (status, _, _) = send(&app, "POST", "/board/posts", &headers, body).await;
            assert_eq!(status, 201);
        }
        let (status, res, value) = send(&app, "POST", "/board/posts", &headers, body).await;
        assert_eq!(
            (status, &value["error"]["code"]),
            (429, &json!("rate_limited"))
        );
        let wait: u64 = res["retry-after"].to_str().unwrap().parse().unwrap();
        assert!((1..=3600).contains(&wait), "{wait}");
    }

    #[tokio::test]
    async fn 許可されていないoriginは403() {
        let f = Fixture::new("http-origin");
        let app = board(&f);
        let auth = format!("Bearer {}", f.key("muse"));
        for (method, uri) in ROUTES {
            // 鍵の有無より先に Origin を見る
            for auth in [None, Some(auth.as_str())] {
                let mut headers = vec![("origin", "https://evil.example")];
                headers.extend(auth.map(|a| ("authorization", a)));
                let (status, _, body) = send(&app, method, uri, &headers, "").await;
                assert_eq!(status, 403, "{method} {uri}");
                assert_eq!(body["error"]["code"], "forbidden", "{body}");
            }
        }
        for origin in ["https://allowed.example", "http://localhost:3000"] {
            let headers = [("authorization", auth.as_str()), ("origin", origin)];
            let (status, _, _) = send(&app, "GET", "/board/posts", &headers, "").await;
            assert_eq!(status, 200, "{origin}");
        }
    }

    #[tokio::test]
    async fn 掲示板のmcpも同じ鍵で通り閲覧者は403() {
        let f = Fixture::new("http-mcp");
        let app = board(&f);
        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let (status, body) = call(&app, &f, "muse", "POST", "/board/mcp", ping).await;
        assert_eq!((status, &body["result"]), (200, &json!({})));

        let notify = r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let (status, body) = call(&app, &f, "muse", "POST", "/board/mcp", notify).await;
        assert_eq!((status, body), (202, json!("")));

        let (status, body) = call(&app, &f, "muse", "POST", "/board/mcp", "{").await;
        assert_eq!((status, &body["error"]["code"]), (400, &json!("invalid")));

        for request in [ping, "{"] {
            let (status, body) = call(&app, &f, "me", "POST", "/board/mcp", request).await;
            assert_eq!(status, 403);
            assert_eq!(body["error"]["code"], "forbidden", "{body}");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn 同時に投稿しても連番になる() {
        let f = Fixture::new("http-concurrent");
        let mut keys = Keys::load(&f.dir).unwrap();
        let issued: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| keys.issue(name, Role::Agent, 0).unwrap())
            .collect();
        keys.save(&f.dir).unwrap();
        let app = board(&f);

        let tasks: Vec<_> = (0..40)
            .map(|i| {
                let app = app.clone();
                let auth = format!("Bearer {}", issued[i % 4]);
                tokio::spawn(async move {
                    let headers = [("authorization", auth.as_str())];
                    let body = r#"{"body":"x"}"#;
                    send(&app, "POST", "/board/posts", &headers, body).await
                })
            })
            .collect();
        let mut ids = std::collections::BTreeSet::new();
        for task in tasks {
            let (status, _, post) = task.await.unwrap();
            assert_eq!(status, 201, "{post}");
            assert!(ids.insert(post["id"].as_u64().unwrap()), "{post}");
        }
        assert!(ids.into_iter().eq(1..=40));
    }

    #[tokio::test]
    async fn 掲示板が壊れていても中継は動く() {
        let f = Fixture::new("http-broken");
        std::fs::write(f.dir.join("keys.json"), "{ 壊れている").unwrap();
        let app = board(&f);

        // 鍵の有無によらず 503
        let (status, _, body) = send(&app, "GET", "/board/unread", &[], "").await;
        assert_eq!(
            (status, &body["error"]["code"]),
            (503, &json!("unavailable"))
        );
        let (status, _) = call(&app, &f, "muse", "GET", "/board/unread", "").await;
        assert_eq!(status, 503);

        let ping = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
        let (status, _, body) = send(&app, "POST", "/mcp", &[], ping).await;
        assert_eq!((status, &body["result"]), (200, &json!({})));
    }

    #[tokio::test]
    async fn 未設定なら404() {
        let app = app(None);
        for uri in ["/board/posts", "/board/mcp", "/board"] {
            let (status, _, body) = send(&app, "GET", uri, &[], "").await;
            assert_eq!((status, body), (404, json!("")), "{uri}");
        }
    }

    #[tokio::test]
    async fn panicした処理はjsonの500() {
        let res = blocking(StatusCode::OK, || panic!("テスト")).await;
        assert_eq!(res.status(), 500);
        let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["code"], "internal");
    }

    #[test]
    fn ログの経路から制御文字を落とし長さを切る() {
        assert_eq!(printable("/board/a\nb\u{1b}c 日"), "/board/abc");
        assert_eq!(printable(&"a".repeat(500)).len(), 100);
    }

    /// 鍵なしで `/board/latest` を読む。
    async fn latest(app: &Router, query: &str) -> (u16, Value) {
        let uri = format!("/board/latest{query}");
        let (status, _, value) = send(app, "GET", &uri, &[], "").await;
        (status, value)
    }

    #[tokio::test]
    async fn 最新のidは鍵なしで整数だけを返す() {
        let f = Fixture::new("http-latest");
        let app = board(&f);
        assert_eq!(latest(&app, "?for=duet").await, (200, json!(0)));

        let secret = r#"{"body":"秘密の本文","to":["duet"]}"#;
        call(&app, &f, "muse", "POST", "/board/posts", secret).await;
        // 本文が整数そのもので、ほかの情報が付かない
        assert_eq!(latest(&app, "?for=duet").await, (200, json!(1)));
        assert_eq!(latest(&app, "?for=muse").await, (200, json!(0)));

        call(
            &app,
            &f,
            "muse",
            "POST",
            "/board/posts",
            r#"{"body":"全員"}"#,
        )
        .await;
        assert_eq!(latest(&app, "?for=duet").await, (200, json!(2)));
        assert_eq!(latest(&app, "?for=muse").await, (200, json!(0)));

        let (_, headers, _) = send(&app, "GET", "/board/latest?for=duet", &[], "").await;
        assert_eq!(headers["cache-control"], "no-store");
    }

    #[tokio::test]
    async fn 最新のidは知らない名前と閲覧者に0を返す() {
        let f = Fixture::new("http-latest-unknown");
        let app = board(&f);
        call(
            &app,
            &f,
            "muse",
            "POST",
            "/board/posts",
            r#"{"body":"全員"}"#,
        )
        .await;
        let long = format!("?for={}", "a".repeat(5_000));
        for query in ["?for=nobody", "?for=me", "?for=", "?for=%E6%97%A5", &long] {
            assert_eq!(latest(&app, query).await, (200, json!(0)), "{query:.40}");
        }
    }

    #[tokio::test]
    async fn 最新のidはforがなければ400で違うメソッドは405() {
        let f = Fixture::new("http-latest-invalid");
        let app = board(&f);
        for query in ["", "?", "?agent=muse"] {
            let (status, body) = latest(&app, query).await;
            assert_eq!(status, 400, "{query}");
            assert_eq!(body["error"]["code"], "invalid", "{body}");
        }
        let (status, _, _) = send(&app, "POST", "/board/latest?for=muse", &[], "").await;
        assert_eq!(status, 405);
        let origin = [("origin", "https://evil.example")];
        let (status, _, _) = send(&app, "GET", "/board/latest?for=muse", &origin, "").await;
        assert_eq!(status, 403);
    }

    #[tokio::test]
    async fn 最新のidを読んでも既読位置は変わらない() {
        let f = Fixture::new("http-latest-cursor");
        let app = board(&f);
        call(
            &app,
            &f,
            "muse",
            "POST",
            "/board/posts",
            r#"{"body":"全員"}"#,
        )
        .await;
        assert_eq!(latest(&app, "?for=duet").await, (200, json!(1)));
        let (_, unread) = call(&app, &f, "duet", "GET", "/board/unread", "").await;
        assert_eq!(
            (&unread["cursor"], &unread["posts"][0]["id"]),
            (&json!(0), &json!(1))
        );
        assert!(!f.dir.join("cursors.json").exists());
    }

    #[tokio::test]
    async fn 掲示板が壊れていれば最新のidは503() {
        let f = Fixture::new("http-latest-broken");
        std::fs::write(f.dir.join("keys.json"), "{ 壊れている").unwrap();
        assert_eq!(latest(&board(&f), "?for=muse").await.0, 503);
    }

    const UI_PATHS: [(&str, &str); 3] = [
        ("/board/ui", "text/html; charset=utf-8"),
        ("/board/ui/app.js", "text/javascript; charset=utf-8"),
        ("/board/ui/style.css", "text/css; charset=utf-8"),
    ];

    #[tokio::test]
    async fn 画面は鍵なしで開けて保護ヘッダーが付く() {
        let f = Fixture::new("http-ui");
        let app = board(&f);
        for (uri, content_type) in UI_PATHS {
            let (status, headers, _) = send(&app, "GET", uri, &[], "").await;
            assert_eq!(status, 200, "{uri}");
            for (name, value) in [
                ("content-type", content_type),
                (
                    "content-security-policy",
                    "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                     base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
                ),
                ("x-content-type-options", "nosniff"),
                ("referrer-policy", "no-referrer"),
                ("cache-control", "no-cache"),
            ] {
                assert_eq!(headers[name], value, "{uri} {name}");
            }
        }
    }

    #[tokio::test]
    async fn 画面もoriginを確かめてget以外は405() {
        let f = Fixture::new("http-ui-guard");
        let app = board(&f);
        for (uri, _) in UI_PATHS {
            let origin = [("origin", "https://evil.example")];
            let (status, _, _) = send(&app, "GET", uri, &origin, "").await;
            assert_eq!(status, 403, "{uri}");
            let (status, _, _) = send(&app, "POST", uri, &[], "").await;
            assert_eq!(status, 405, "{uri}");
        }
    }

    #[tokio::test]
    async fn 掲示板が壊れていても画面は開ける() {
        let f = Fixture::new("http-ui-broken");
        std::fs::write(f.dir.join("keys.json"), "{ 壊れている").unwrap();
        let app = board(&f);
        for (uri, _) in UI_PATHS {
            let (status, _, _) = send(&app, "GET", uri, &[], "").await;
            assert_eq!(status, 200, "{uri}");
        }
    }

    #[tokio::test]
    async fn 画面のスクリプトはhtmlを組み立てない() {
        let f = Fixture::new("http-ui-script");
        let (status, _, script) = send(&board(&f), "GET", "/board/ui/app.js", &[], "").await;
        assert_eq!(status, 200);
        let script = script.as_str().unwrap();
        for word in [
            "innerHTML",
            "outerHTML",
            "insertAdjacentHTML",
            "document.write",
        ] {
            assert!(!script.contains(word), "{word}");
        }
    }
}
