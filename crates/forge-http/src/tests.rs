use super::*;
use gpui::{TestAppContext, VisualTestContext};

#[test]
fn environments_merge_and_pick() {
    let mut envs = Environments::default();
    envs.merge(r#"{ "$shared": { "version": "v1" }, "prod": { "host": "https://api" }, "dev": { "host": "http://localhost", "port": 5000 } }"#);
    envs.merge(r#"{ "dev": { "token": "secret" } }"#);
    assert_eq!(envs.pick(None).as_deref(), Some("dev"), "a development environment by default");
    assert_eq!(envs.pick(Some("prod")).as_deref(), Some("prod"));
    assert_eq!(envs.pick(Some("gone")).as_deref(), Some("dev"));
    let vars = envs.variables(Some("dev"));
    assert_eq!((vars["host"].as_str(), vars["port"].as_str(), vars["token"].as_str(), vars["version"].as_str()), ("http://localhost", "5000", "secret", "v1"));
    assert_eq!(Environments::default().pick(None), None);
}

#[test]
fn resolves_variables_from_everywhere() {
    let text = "@base = {{host}}:{{port}}\n\n# @name me\nGET {{base}}/me?id={{$randomInt 5 6}}\nAuthorization: Bearer {{login.response.body.$.token}}\nX-Location: {{login.response.headers.location}}\n";
    let mut envs = Environments::default();
    envs.merge(r#"{ "dev": { "host": "http://localhost", "port": 5000 } }"#);
    let file = Path::new("/p/api.http");
    let mut responses = HashMap::new();
    responses.insert((file.to_path_buf(), "login".to_string()), Stored { headers: vec![("Location".into(), "/home".into())], body: r#"{"token":"t0"}"#.into(), ..Default::default() });
    let spec = parse::request_at(text, 3).unwrap();
    let resolved = resolve(&spec, text, file, Some("dev"), &envs, &responses).unwrap();
    assert_eq!(resolved.url, "http://localhost:5000/me?id=5");
    assert_eq!(resolved.headers, [("Authorization".to_string(), "Bearer t0".to_string()), ("X-Location".to_string(), "/home".to_string())]);
    assert_eq!(resolved.name.as_deref(), Some("me"));

    let error = resolve(&spec, text, file, None, &Environments::default(), &HashMap::new()).unwrap_err().to_string();
    assert_eq!(error, "undefined: host, port, login.response.body.$.token, login.response.headers.location");
}

fn resolve_text(text: &str, responses: &HashMap<(PathBuf, String), Stored>) -> Resolved {
    let spec = parse::request_at(text, 0).unwrap();
    resolve(&spec, text, Path::new("/p/a.http"), None, &Environments::default(), responses).unwrap()
}

#[test]
fn writes_out_what_clients_do_on_their_own() {
    let resolved = resolve_text("@user = user\n@pass = password\n@q = año nuevo\nGET /search?q={{q}}\nHost: api.test\nAuthorization: Basic {{user}}:{{pass}}\nX-Other: Basic a:b\n", &HashMap::new());
    assert_eq!(resolved.url, "http://api.test/search?q=a%C3%B1o%20nuevo", "completed from Host and encoded");
    assert_eq!(resolved.headers[1], ("Authorization".to_string(), "Basic dXNlcjpwYXNzd29yZA==".to_string()));
    assert_eq!(resolved.headers[2], ("X-Other".to_string(), "Basic a:b".to_string()), "only Authorization");

    let form = resolve_text("@name = Ana & Bea\nPOST http://x/\nContent-Type: application/x-www-form-urlencoded\n\nname={{name}}\n&city=San José\n", &HashMap::new());
    assert_eq!(form.body.as_deref(), Some("name=Ana%20%26%20Bea&city=San%20Jos%C3%A9"));

    let graphql = resolve_text("@id = 7\nPOST http://x/graphql\nX-Request-Type: GraphQL\n\nquery User($id: ID!) { user(id: $id) { name } }\n\n{ \"id\": {{id}} }\n", &HashMap::new());
    assert_eq!(graphql.headers, [("Content-Type".to_string(), "application/json".to_string())], "the marker goes, JSON comes");
    let body: serde_json::Value = serde_json::from_str(graphql.body.as_deref().unwrap()).unwrap();
    assert_eq!((body["operationName"].as_str(), &body["variables"]), (Some("User"), &serde_json::json!({ "id": 7 })));

    let mut responses = HashMap::new();
    let stored = Stored { request_headers: vec![("X-Id".into(), "42".into())], request_body: r#"{"user":"ana"}"#.into(), ..Default::default() };
    responses.insert((PathBuf::from("/p/a.http"), "login".to_string()), stored);
    let again = resolve_text("GET http://x/{{login.request.body.$.user}}\nX-Id: {{login.request.headers.x-id}}\n", &responses);
    assert_eq!((again.url.as_str(), again.headers[0].1.as_str()), ("http://x/ana", "42"), "what an earlier request sent");

    let spec = parse::request_at("# @prompt otp\nGET http://x/?otp={{otp}}\n", 0).unwrap();
    let prompted = HashMap::from([("otp".to_string(), "123456".to_string())]);
    let resolved = resolve_with(&spec, "", Path::new("/p/a.http"), None, &Environments::default(), &HashMap::new(), &prompted).unwrap();
    assert_eq!(resolved.url, "http://x/?otp=123456");
}

#[test]
fn sends_binary_files_in_bodies() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("logo.png"), [0x89, b'P', 0, 1]).unwrap();
    let file = dir.path().join("a.http");
    let text = "POST http://x/upload\nContent-Type: image/png\n\n< ./logo.png\n";
    let spec = parse::request_at(text, 0).unwrap();
    let resolved = resolve(&spec, text, &file, None, &Environments::default(), &HashMap::new()).unwrap();
    assert_eq!(resolved.bytes.as_deref(), Some([0x89, b'P', 0, 1].as_slice()));
    assert_eq!(resolved.body.as_deref(), Some("< ./logo.png (4 bytes)"));
    let client = http_client::FakeHttpClient::create(|mut request| async move {
        let mut body = Vec::new();
        request.body_mut().read_to_end(&mut body).await.unwrap();
        Ok(http_client::Response::builder().status(200).body(format!("{body:?}").into()).unwrap())
    });
    let exchange = futures::executor::block_on(send(client, &resolved)).unwrap();
    assert_eq!(String::from_utf8_lossy(&exchange.body), "[137, 80, 0, 1]");
}

#[test]
fn dates_move_and_take_formats() {
    let now = chrono::DateTime::parse_from_rfc3339("2026-03-31T10:20:30.456Z").unwrap().to_utc();
    assert_eq!(shift(now, &["-1", "M"]).unwrap().to_rfc3339(), "2026-02-28T10:20:30.456+00:00");
    assert_eq!(shift(now, &["2", "h"]).unwrap().timestamp() - now.timestamp(), 7200);
    assert_eq!(shift(now, &["1", "y"]).unwrap().format("%Y").to_string(), "2027");
    assert_eq!(shift(now, &["1", "fortnight"]), None);
    assert_eq!(format_date(now, "iso8601", false), "2026-03-31T10:20:30.456Z");
    assert_eq!(format_date(now, "rfc1123", false), "Tue, 31 Mar 2026 10:20:30 GMT");
    assert_eq!(format_date(now, "DD/MM/YYYY HH:mm:ss.SSS [at] dddd", false), "31/03/2026 10:20:30.456 at Tuesday");
    assert_eq!(format_date(now, "X", false), now.timestamp().to_string());
    let resolver = FileResolver { file: Path::new("/p/a.http"), responses: &HashMap::new() };
    let vars = HashMap::new();
    let date = parse::substitute(r#"{{$datetime "YYYY-MM-DD" 1 d}}"#, &vars, &resolver).unwrap();
    assert_eq!(date, (chrono::Utc::now() + chrono::TimeDelta::days(1)).format("%Y-%m-%d").to_string());
}

/// A login that answers `302` with a session cookie: the redirect is followed here, the
/// cookie kept and sent to the next request; `@no-redirect` and `@no-cookie-jar` turn
/// that off; Digest credentials answer the server's challenge.
#[test]
fn follows_redirects_keeping_cookies_and_answers_digest() {
    let client = http_client::FakeHttpClient::create(|request| async move {
        let cookie = request.headers().get("cookie").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let auth = request.headers().get("authorization").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let response = http_client::Response::builder();
        let response = match (request.method().as_str(), request.uri().path()) {
            ("POST", "/login") => response.status(302).header("location", "/home").header("set-cookie", "session=s1; Path=/"),
            ("GET", "/home") => response.status(200),
            ("GET", "/digest") if auth.starts_with("Digest username=\"ana\"") && auth.contains("response=") => response.status(200),
            ("GET", "/digest") => response.status(401).header("www-authenticate", r#"Digest realm="r", nonce="n", qop="auth""#),
            (method, path) => response.status(500).header("x-unexpected", format!("{method} {path}")),
        };
        Ok(response.body(format!("cookie={cookie};auth={auth}").into()).unwrap())
    });
    let jar = Arc::new(Mutex::new(cookies::Jar::default()));
    let run = |request: &Resolved| futures::executor::block_on(send_with(client.clone(), request, MAX_BODY, Some(jar.clone()), |_| {})).unwrap();
    let login = Resolved { method: "POST".into(), url: "http://api.test/login".into(), body: Some("{}".into()), ..Default::default() };
    let exchange = run(&login);
    assert_eq!(exchange.status, 200, "{:?}", exchange.headers);
    assert_eq!(String::from_utf8_lossy(&exchange.body), "cookie=session=s1;auth=", "302 after POST goes on as GET, with the cookie it set");

    let held = run(&Resolved { no_redirect: true, ..login.clone() });
    assert_eq!(held.status, 302, "@no-redirect");
    let home = Resolved { method: "GET".into(), url: "http://api.test/home".into(), ..Default::default() };
    assert_eq!(String::from_utf8_lossy(&run(&Resolved { no_cookie_jar: true, ..home.clone() }).body), "cookie=;auth=", "@no-cookie-jar");
    assert_eq!(String::from_utf8_lossy(&run(&home).body), "cookie=session=s1;auth=");

    let digest = Resolved { method: "GET".into(), url: "http://api.test/digest".into(), headers: vec![("Authorization".into(), "Digest ana secret".into())], ..Default::default() };
    assert_eq!(run(&digest).status, 200, "answered the challenge");
}

#[test]
fn renders_json_responses_with_headers_as_comments() {
    let request = Resolved { name: None, method: "GET".into(), url: "http://x/y".into(), headers: vec![], ..Default::default() };
    let exchange = Exchange { status: 200, reason: "OK".into(), elapsed: Duration::from_millis(12), headers: vec![("content-type".into(), "application/json".into())], body: br#"{"a":1}"#.to_vec(), received: 7, spilled: None };
    let (text, json) = render(&request, Some("dev"), &exchange, None);
    assert!(json);
    assert_eq!(text, "// 200 OK · 12 ms · 7 B\n// GET http://x/y  (environment: dev)\n// \n// content-type: application/json\n\n{\n  \"a\": 1\n}\n");
    let plain = Exchange { body: b"hello".to_vec(), headers: vec![], ..exchange };
    let (text, json) = render(&request, None, &plain, None);
    assert!(!json);
    assert!(text.starts_with("200 OK") && text.ends_with("\nhello\n"), "{text}");
}

/// ⌘↩ in a `.http` file sends the request under the cursor, shows the response beside it
/// and lets the next request use it.
#[gpui::test]
async fn sends_the_request_at_the_cursor(cx: &mut TestAppContext) {
    let params = cx.update(workspace::AppState::test);
    let client = http_client::FakeHttpClient::create(|request| async move {
        let auth = request.headers().get("authorization").map(|v| v.to_str().unwrap().to_string()).unwrap_or_default();
        let body = match request.uri().path() {
            "/login" => r#"{"token":"abc"}"#.to_string(),
            // Never answers, to be cancelled.
            "/slow" => futures::future::pending::<String>().await,
            _ => format!(r#"{{"auth":"{auth}"}}"#),
        };
        Ok(http_client::Response::builder().status(200).header("content-type", "application/json").body(body.into()).unwrap())
    });
    cx.update(|cx| {
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        editor::init(cx);
        init(cx);
        cx.set_http_client(client);
    });
    let text = "# @name login\nPOST http://api.test/login\n\n{}\n\n###\nGET http://api.test/me\nAuthorization: Bearer {{login.response.body.$.token}}\n";
    params.fs.as_fake().insert_tree("/root", serde_json::json!({ "api.http": text })).await;
    let project = project::Project::test(params.fs.clone(), ["/root".as_ref()], cx).await;
    let window = cx.add_window(|window, cx| workspace::MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window.read_with(cx, |mw, _| mw.workspace().clone()).unwrap();
    let cx = &mut VisualTestContext::from_window(window.into(), cx);
    let item = workspace.update_in(cx, |ws, window, cx| ws.open_abs_path(PathBuf::from("/root/api.http"), workspace::OpenOptions::default(), window, cx)).await.unwrap();
    let editor = item.downcast::<Editor>().unwrap();

    let send_from_row = |row: u32, cx: &mut VisualTestContext| {
        editor.update_in(cx, |e, window, cx| {
            let point = language::Point::new(row, 0);
            e.change_selections(Default::default(), window, cx, |s| s.select_ranges([point..point]));
        });
        workspace.update_in(cx, |ws, window, cx| send_at_cursor(ws, None, window, cx));
        cx.run_until_parked();
        // The tab shows what arrives every 100 ms.
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
    };
    let response = |cx: &mut VisualTestContext| {
        let view = cx.update(|_, cx| cx.global::<HttpState>().views.get(Path::new("/root/api.http")).and_then(|v| v.upgrade())).expect("a response tab");
        view.read_with(cx, |e, cx| e.buffer().read(cx).as_singleton().unwrap().read(cx).text())
    };

    send_from_row(1, cx);
    assert!(response(cx).ends_with("{\n  \"token\": \"abc\"\n}\n"), "{}", response(cx));
    send_from_row(6, cx);
    assert!(response(cx).ends_with("{\n  \"auth\": \"Bearer abc\"\n}\n"), "the second request used the first one's response: {}", response(cx));
    // The run button on a request line sends that request.
    let click = cx.update(|_, cx| cx.global::<editor::RunIndicatorClick>().0.clone());
    assert!(cx.update(|window, cx| click(Path::new("/root/api.http"), 1, window, cx)), "handled");
    assert!(!cx.update(|window, cx| click(Path::new("/root/main.rs"), 1, window, cx)), "other files' buttons are left alone");
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(response(cx).ends_with("{\n  \"token\": \"abc\"\n}\n"), "{}", response(cx));
    let tabs = workspace.read_with(cx, |ws, cx| ws.panes().iter().map(|p| p.read(cx).items_len()).sum::<usize>());
    assert_eq!(tabs, 2, "one response tab per .http file, reused");
    let active = workspace.read_with(cx, |ws, cx| ws.active_item(cx).and_then(|i| i.downcast::<Editor>()));
    assert_eq!(active, Some(editor), "the .http file keeps the focus");

    // Every request goes into the history, newest last; sending one from it again works.
    let sent: Vec<(String, Option<u16>)> = cx.update(|_, cx| history::entries(cx).iter().map(|e| (e.request.url.clone(), e.status)).collect());
    assert_eq!(sent, [("http://api.test/login".to_string(), Some(200)), ("http://api.test/me".to_string(), Some(200)), ("http://api.test/login".to_string(), Some(200))]);
    let again = cx.update(|_, cx| history::entries(cx)[1].clone());
    workspace.update_in(cx, |ws, window, cx| dispatch(ws, again.file, again.request, again.environment, window, cx));
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(response(cx).ends_with("{\n  \"auth\": \"Bearer abc\"\n}\n"), "{}", response(cx));
    assert_eq!(cx.update(|_, cx| history::entries(cx).len()), 4);

    // A request that doesn't answer can be cancelled.
    let slow = Resolved { name: None, method: "GET".into(), url: "http://api.test/slow".into(), headers: vec![], ..Default::default() };
    workspace.update_in(cx, |ws, window, cx| dispatch(ws, PathBuf::from("/root/api.http"), slow, None, window, cx));
    cx.run_until_parked();
    assert!(cx.update(|_, cx| cx.global::<HttpState>().requests.contains_key(Path::new("/root/api.http"))), "still waiting");
    workspace.update_in(cx, |ws, _, cx| cancel_request(ws, cx));
    assert_eq!(response(cx), "// Cancelled.\n");
    assert!(cx.update(|_, cx| cx.global::<HttpState>().requests.is_empty()));
}

/// A body that arrives a few bytes at a time.
struct Trickle(Vec<u8>, usize);

impl futures::AsyncRead for Trickle {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, _: &mut std::task::Context<'_>, buf: &mut [u8]) -> std::task::Poll<std::io::Result<usize>> {
        let start = self.1;
        let end = (start + 4).min(self.0.len()).min(start + buf.len());
        buf[..end - start].copy_from_slice(&self.0[start..end]);
        self.1 = end;
        std::task::Poll::Ready(Ok(end - start))
    }
}

#[test]
fn streams_the_body_as_it_arrives() {
    let client = http_client::FakeHttpClient::create(|_| async move {
        let body = http_client::AsyncBody::from_reader(Trickle(b"data: 1\ndata: 2\n".to_vec(), 0));
        Ok(http_client::Response::builder().status(200).header("content-type", "text/event-stream").body(body).unwrap())
    });
    let request = Resolved { name: None, method: "GET".into(), url: "http://x/events".into(), headers: vec![], ..Default::default() };
    let mut seen = Vec::new();
    let exchange = futures::executor::block_on(send_streaming(client, &request, |partial| seen.push(partial.body.len()))).unwrap();
    assert_eq!(seen, [0, 4, 8, 12, 16], "the status and headers first, then each chunk");
    assert_eq!(exchange.body, b"data: 1\ndata: 2\n");
    assert_eq!(exchange.received, 16);
    let partial = Exchange { body: b"data: 1\n".to_vec(), received: 8, ..exchange };
    let head = render_head(&request, &partial);
    assert!(head.starts_with("200 OK · ") && head.contains("receiving 8 B…") && head.ends_with("content-type: text/event-stream\n\n"), "{head}");
}

/// Past the limit, the body goes to a file as it arrives; the tab shows its beginning and
/// where the rest is.
#[test]
fn keeps_large_bodies_on_disk() {
    let client = http_client::FakeHttpClient::create(|_| async move {
        let body = http_client::AsyncBody::from_reader(Trickle(br#"{"items": [1, 2, 3, 4, 5, 6]}"#.to_vec(), 0));
        Ok(http_client::Response::builder().status(200).header("content-type", "application/json").body(body).unwrap())
    });
    let request = Resolved { name: Some("list".into()), method: "GET".into(), url: "http://x/items".into(), headers: vec![], ..Default::default() };
    let exchange = futures::executor::block_on(send_limited(client, &request, 10, |_| {})).unwrap();
    assert_eq!((exchange.body.len(), exchange.received), (10, 29));
    let path = exchange.spilled.clone().expect("the body went to a file");
    assert_eq!(std::fs::read(&path).unwrap(), br#"{"items": [1, 2, 3, 4, 5, 6]}"#, "all of it");
    assert!(path.file_name().unwrap().to_string_lossy().starts_with("list-"));
    let (text, json) = render(&request, None, &exchange, None);
    assert!(!json, "the part shown isn't the whole JSON");
    assert!(text.contains(r#"{"items": "#) && text.contains("19 B more: the response is 29 B, all of it in"), "{text}");
    assert_eq!(save_body(Path::new("/p/api.http"), &exchange).unwrap(), path, "already saved");
    std::fs::remove_file(path).ok();
}

/// The tab gets only what is new each time, and characters split between two pieces
/// show once whole.
#[test]
fn sends_the_tab_only_what_is_new() {
    let exchange = |body: &[u8], received: usize| Exchange {
        status: 200,
        reason: "OK".into(),
        elapsed: Duration::from_millis(1),
        headers: vec![("content-type".into(), "text/plain".into())],
        body: body.to_vec(),
        received,
        spilled: None,
    };
    let first = Arrived::since(&exchange(b"", 0), 0);
    assert!(first.head.is_some() && first.bytes.is_empty());
    let more = Arrived::since(&exchange("añ".as_bytes(), 3), 0);
    assert!(more.head.is_none() && more.bytes == "añ".as_bytes());
    let later = Arrived::since(&exchange("añb".as_bytes(), 4), 3);
    assert_eq!(later.bytes, b"b");

    let mut shown = Shown::default();
    shown.pending.extend(&"añ".as_bytes()[..2]);
    assert_eq!(shown.take_text(), "a", "half an ñ waits");
    shown.pending.extend(&"añ".as_bytes()[2..]);
    assert_eq!(shown.take_text(), "ñ");
}

#[test]
fn saves_binary_bodies() {
    let png = Exchange { status: 200, reason: "OK".into(), elapsed: Duration::from_millis(5), headers: vec![("Content-Type".into(), "image/png".into())], body: vec![0x89, b'P', b'N', b'G', 0], received: 5, spilled: None };
    assert!(png.is_binary());
    let json = Exchange { headers: vec![("content-type".into(), "application/json; charset=utf-8".into())], body: b"{}".to_vec(), ..png };
    assert!(!json.is_binary());
    let unknown = Exchange { headers: vec![], body: vec![0xff, 0xfe, 0x00], ..json };
    assert!(unknown.is_binary(), "not UTF-8");
    let png = Exchange { headers: vec![("Content-Type".into(), "image/png".into())], body: vec![0x89, b'P', b'N', b'G', 0], ..unknown };
    let path = save_body(Path::new("/p/api.http"), &png).unwrap();
    assert!(path.file_name().unwrap().to_string_lossy().starts_with("api-") && path.extension().unwrap() == "png");
    assert_eq!(std::fs::read(&path).unwrap(), png.body);
    let request = Resolved { name: None, method: "GET".into(), url: "http://x/logo".into(), headers: vec![], ..Default::default() };
    let (text, json) = render(&request, None, &png, Some(&path));
    assert!(!json && text.ends_with(&format!("(5 B of image/png, saved to {})\n", path.display())), "{text}");
    std::fs::remove_file(path).ok();
}

/// With Forge's real HTTP client, against a server that sends its body slowly:
/// `FORGE_HTTP_SLOW_URL=http://127.0.0.1:8765/ cargo test -p forge-http -- --ignored --nocapture`
#[test]
#[ignore]
fn streams_from_a_real_server() {
    let Ok(url) = std::env::var("FORGE_HTTP_SLOW_URL") else { return };
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _guard = runtime.enter();
    let client: Arc<dyn HttpClient> = Arc::new(reqwest_client::ReqwestClient::user_agent("Forge test").unwrap());
    let request = Resolved { name: None, method: "GET".into(), url, headers: vec![], ..Default::default() };
    let started = Instant::now();
    let mut seen: Vec<(u128, usize)> = Vec::new();
    let exchange = futures::executor::block_on(send_streaming(client, &request, |partial| seen.push((started.elapsed().as_millis(), partial.body.len())))).unwrap();
    println!("{seen:?}");
    assert!(seen.len() >= 3, "the body came in pieces: {seen:?}");
    assert!(seen[1].0 + 300 < seen.last().unwrap().0, "the first piece came long before the last: {seen:?}");
    assert_eq!(String::from_utf8_lossy(&exchange.body), "one\ntwo\nthree\n");
}
