use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::docker::{Client, Endpoint};

const SERVICES: &str = r#"[
    {"ID":"abc1","Spec":{"Name":"lockheed-banc","TaskTemplate":{"ContainerSpec":{"Env":["SECRET=xyz"]}}}},
    {"ID":"def2","Spec":{"Name":"lockheed-gpu"}},
    {"ID":"zzz9","Spec":{"Name":"other"}}
]"#;

/// 2026-12-03T22:47:0<n>Z in nanoseconds.
fn at(n: i64) -> i64 {
    1_796_338_020_000_000_000 + n * 1_000_000_000
}

fn frame(stream: u8, text: &str) -> Vec<u8> {
    let mut out = vec![stream, 0, 0, 0];
    out.extend_from_slice(&(text.len() as u32).to_be_bytes());
    out.extend_from_slice(text.as_bytes());
    out
}

/// Three lines on stdout and one on stderr, a second apart, starting at `at(1)`.
fn banc_logs() -> Vec<u8> {
    let mut body = frame(1, "2026-12-03T22:47:01Z starting\n");
    body.extend(frame(1, "2026-12-03T22:47:02Z error: disk\n"));
    body.extend(frame(2, "2026-12-03T22:47:03Z warning on stderr\n"));
    body.extend(frame(1, "2026-12-03T22:47:04Z healthcheck ok\n"));
    body
}

/// A fake engine on a local port: the service list, and the logs of the services it was given, by id. It records
/// every path it was asked for.
async fn engine(services: String, logs: Vec<(&'static str, u16, Vec<u8>)>) -> (Logs, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address").to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut head = vec![0u8; 4096];
            let n = stream.read(&mut head).await.unwrap_or(0);
            let head = String::from_utf8_lossy(&head[..n]).into_owned();
            let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
            record.lock().expect("lock").push(path.clone());
            let (status, kind, body) = match path.strip_prefix("/services/") {
                None if path == "/services" => (200, "application/json", services.clone().into_bytes()),
                Some(rest) => {
                    let id = rest.split('/').next().unwrap_or_default();
                    match logs.iter().find(|(known, ..)| *known == id) {
                        Some((_, status, body)) => (*status, "application/vnd.docker.multiplexed-stream", body.clone()),
                        None => (404, "text/plain", Vec::new()),
                    }
                }
                None => (404, "text/plain", Vec::new()),
            };
            let reply = format!("HTTP/1.0 {status} X\r\nContent-Type: {kind}\r\n\r\n").into_bytes();
            let _ = stream.write_all(&[reply, body].concat()).await;
        }
    });
    let client = Client::new(Endpoint::Tcp(address), Duration::from_secs(5));
    (Logs::new(client, vec!["lockheed-*".into()]), seen)
}

async fn banc() -> (Logs, Arc<Mutex<Vec<String>>>) {
    engine(
        SERVICES.into(),
        vec![("abc1", 200, banc_logs()), ("def2", 200, Vec::new())],
    )
    .await
}

async fn ask(logs: &Logs, path: &str, query: &str) -> (String, Value) {
    let answer = answer_at(logs, path, query, at(10)).await;
    let body = serde_json::from_str(&answer.body).unwrap_or(Value::String(answer.body));
    (answer.status.to_owned(), body)
}

/// The lines of every stream, oldest first (Grafana merges the streams by time).
fn lines(body: &Value) -> Vec<String> {
    let mut all: Vec<(i64, String)> = body["data"]["result"]
        .as_array()
        .expect("streams")
        .iter()
        .flat_map(|s| s["values"].as_array().expect("values").iter())
        .map(|v| {
            (
                v[0].as_str().expect("time").parse().expect("nanoseconds"),
                v[1].as_str().expect("line").to_owned(),
            )
        })
        .collect();
    all.sort();
    all.into_iter().map(|(_, text)| text).collect()
}

/// A LogQL expression as a client sends it in a URL.
fn encoded(logql: &str) -> String {
    logql.replace('%', "%25").replace('+', "%2B").replace('&', "%26")
}

fn range(selector: &str, extra: &str) -> String {
    format!("query={}&start={}&end={}{extra}", encoded(selector), at(0), at(10))
}

#[tokio::test]
async fn labels_and_the_services_that_are_allowed() {
    let (logs, _) = banc().await;
    let (status, body) = ask(&logs, "/loki/api/v1/labels", "").await;
    assert_eq!(
        (status.as_str(), &body["data"]),
        ("200 OK", &json!(["service", "stream"]))
    );
    let (_, body) = ask(&logs, "/loki/api/v1/label/service/values", "").await;
    assert_eq!(body["data"], json!(["lockheed-banc", "lockheed-gpu"]));
    let (_, body) = ask(&logs, "/loki/api/v1/label/stream/values", "").await;
    assert_eq!(body["data"], json!(["stderr", "stdout"]));
    let (_, body) = ask(&logs, "/loki/api/v1/label/other/values", "").await;
    assert_eq!(body["data"], json!([]));
    let (_, body) = ask(&logs, "/loki/api/v1/series", "").await;
    assert_eq!(
        body["data"],
        json!([{"service": "lockheed-banc"}, {"service": "lockheed-gpu"}])
    );
    assert_eq!(ask(&logs, "/loki/api/v1/nothing", "").await.0, "404 Not Found");
}

#[tokio::test]
async fn newest_lines_first_cut_to_the_limit() {
    let (logs, seen) = banc().await;
    let query = range(r#"{service="lockheed-banc"}"#, "&limit=2");
    let (status, body) = ask(&logs, "/loki/api/v1/query_range", &query).await;
    assert_eq!(status, "200 OK");
    assert_eq!(body["data"]["resultType"], "streams");
    assert_eq!(lines(&body).len(), 2);
    let all: Vec<_> = body["data"]["result"].as_array().expect("streams").iter().collect();
    // stderr is its own stream, with the labels of the service and the output.
    let stderr = all
        .iter()
        .find(|s| s["stream"]["stream"] == "stderr")
        .expect("stderr stream");
    assert_eq!(
        stderr["stream"],
        json!({"service": "lockheed-banc", "stream": "stderr"})
    );
    assert_eq!(stderr["values"], json!([[at(3).to_string(), "warning on stderr"]]));
    let stdout = all
        .iter()
        .find(|s| s["stream"]["stream"] == "stdout")
        .expect("stdout stream");
    assert_eq!(stdout["values"], json!([[at(4).to_string(), "healthcheck ok"]]));
    let asked = seen.lock().expect("lock").clone();
    let path = asked.iter().find(|p| p.contains("/logs")).expect("a log request");
    assert!(path.starts_with("/services/abc1/logs?"), "{path}");
    assert!(
        path.contains("tail=2") && path.contains("timestamps=1") && path.contains("details=0"),
        "{path}"
    );
    assert!(path.contains(&format!("since={}", at(0) / 1_000_000_000)), "{path}");
}

#[tokio::test]
async fn forward_gives_the_oldest_first() {
    let (logs, seen) = banc().await;
    let query = range(r#"{service="lockheed-banc"}"#, "&limit=2&direction=forward");
    let (_, body) = ask(&logs, "/loki/api/v1/query_range", &query).await;
    assert_eq!(lines(&body), ["starting", "error: disk"]);
    assert!(seen.lock().expect("lock").iter().any(|p| p.contains("tail=5000")));
}

#[tokio::test]
async fn filters_and_streams_narrow_the_lines() {
    let (logs, seen) = banc().await;
    let query = range(r#"{service="lockheed-banc"} |= "o" != "health""#, "&direction=forward");
    let (_, body) = ask(&logs, "/loki/api/v1/query_range", &query).await;
    assert_eq!(lines(&body), ["error: disk", "warning on stderr"]);
    assert!(seen.lock().expect("lock").iter().any(|p| p.contains("tail=5000")));
    let query = range(r#"{service="lockheed-banc", stream="stderr"}"#, "");
    let (_, body) = ask(&logs, "/loki/api/v1/query_range", &query).await;
    assert_eq!(lines(&body), ["warning on stderr"]);
}

#[tokio::test]
async fn the_window_is_half_open() {
    let (logs, _) = banc().await;
    // [at(2), at(4)): the line at 2 and 3 are in, the one at 4 is out, and so is the one at 1.
    let query = format!(
        "query={{service=\"lockheed-banc\"}}&start={}&end={}&direction=forward",
        at(2),
        at(4)
    );
    let (_, body) = ask(&logs, "/loki/api/v1/query_range", &query).await;
    assert_eq!(lines(&body), ["error: disk", "warning on stderr"]);
}

#[tokio::test]
async fn a_service_outside_the_allowlist_is_never_read() {
    let (logs, seen) = banc().await;
    let (status, body) = ask(&logs, "/loki/api/v1/query_range", &range(r#"{service="other"}"#, "")).await;
    assert_eq!(status, "200 OK");
    assert_eq!(body["data"]["result"], json!([]));
    assert!(seen.lock().expect("lock").iter().all(|p| !p.contains("zzz9")));
}

#[tokio::test]
async fn nothing_of_a_service_definition_leaves_the_relay() {
    let (logs, _) = banc().await;
    for (path, query) in [
        ("/loki/api/v1/series", String::new()),
        ("/loki/api/v1/label/service/values", String::new()),
        ("/loki/api/v1/query_range", range(r#"{service=~".+"}"#, "")),
    ] {
        let answer = answer_at(&logs, path, &query, at(10)).await;
        assert!(
            !answer.body.contains("xyz") && !answer.body.contains("SECRET"),
            "{path}: {}",
            answer.body
        );
    }
}

#[tokio::test]
async fn metric_queries_have_no_data() {
    let (logs, _) = banc().await;
    let query = range(
        r#"sum by (service) (count_over_time({service="lockheed-banc"}[1m]))"#,
        "",
    );
    let (status, body) = ask(&logs, "/loki/api/v1/query_range", &query).await;
    assert_eq!(status, "200 OK");
    assert_eq!(body["data"], json!({"resultType": "matrix", "result": []}));
}

#[tokio::test]
async fn bad_requests_are_explained() {
    let (logs, _) = banc().await;
    for (query, said) in [
        (range(r#"{pod="a"}"#, ""), "unknown label"),
        (range(r#"{service="a"} |~ "x""#, ""), "regular-expression"),
        (range(r#"{service="a"}"#, "&limit=many"), "limit"),
        (range(r#"{service="a"}"#, "&direction=sideways"), "direction"),
        (
            format!("query={{service=\"a\"}}&start={}&end={}", at(5), at(1)),
            "start is after end",
        ),
        (
            "query={service=\"a\"}&start=yesterday".to_owned(),
            "cannot read the time",
        ),
        (String::new(), "missing query"),
    ] {
        let answer = answer_at(&logs, "/loki/api/v1/query_range", &query, at(10)).await;
        assert_eq!(answer.status, "400 Bad Request", "{query}");
        assert!(answer.body.contains(said), "{query}: {}", answer.body);
    }
}

#[tokio::test]
async fn too_many_services_in_one_query() {
    let many: Vec<String> = (0..=MAX_SERVICES)
        .map(|i| format!(r#"{{"ID":"s{i}","Spec":{{"Name":"lockheed-{i}"}}}}"#))
        .collect();
    let (logs, _) = engine(format!("[{}]", many.join(",")), Vec::new()).await;
    let answer = answer_at(
        &logs,
        "/loki/api/v1/query_range",
        &range(r#"{service=~".+"}"#, ""),
        at(10),
    )
    .await;
    assert_eq!(answer.status, "400 Bad Request");
    assert!(answer.body.contains("name the services"), "{}", answer.body);
}

#[tokio::test]
async fn engine_trouble_is_a_bad_gateway_with_the_reason() {
    let (logs, _) = engine(SERVICES.into(), vec![("abc1", 501, Vec::new())]).await;
    let answer = answer_at(
        &logs,
        "/loki/api/v1/query_range",
        &range(r#"{service="lockheed-banc"}"#, ""),
        at(10),
    )
    .await;
    assert_eq!(answer.status, "502 Bad Gateway");
    assert!(
        answer.body.contains("lockheed-banc") && answer.body.contains("logging driver"),
        "{}",
        answer.body
    );
    let gone = Logs::new(
        Client::new(
            Endpoint::Unix("/nonexistent/docker.sock".into()),
            Duration::from_secs(1),
        ),
        vec!["*".into()],
    );
    assert_eq!(answer_at(&gone, "/loki/api/v1/labels", "", 0).await.status, "200 OK");
    assert_eq!(
        answer_at(&gone, "/loki/api/v1/series", "", 0).await.status,
        "502 Bad Gateway"
    );
}

#[test]
fn percent_encoding() {
    assert_eq!(decode("%7Bservice%3D%22a%22%7D"), r#"{service="a"}"#);
    assert_eq!(decode("a+b%20c"), "a b c");
    assert_eq!(decode("100%"), "100%");
    assert_eq!(decode("%zz%4"), "%zz%4");
    assert_eq!(
        params("query=%7Bx%7D&limit=5&flag&&"),
        [
            ("query".into(), "{x}".into()),
            ("limit".into(), "5".into()),
            ("flag".into(), String::new())
        ]
    );
}

#[test]
fn times_follow_loki() {
    assert_eq!(timestamp("1796338021000000000"), Ok(1_796_338_021_000_000_000));
    assert_eq!(timestamp("1796338021.5"), Ok(1_796_338_021_500_000_000));
    assert_eq!(timestamp("2026-12-03T22:47:01Z"), Ok(1_796_338_021_000_000_000));
    assert!(timestamp("later").is_err());
}

/// Grafana's « Save & test » sends the instant query `vector(1)+vector(1)` and wants a single sample worth 2; an
/// empty vector made the data source check fail although the relay answered.
#[tokio::test]
async fn grafana_data_source_check() {
    let (logs, seen) = banc().await;
    let query = format!(
        "direction=backward&query={}&time=4000000000",
        encoded("vector(1)+vector(1)")
    );
    let (status, body) = ask(&logs, "/loki/api/v1/query", &query).await;
    assert_eq!(status, "200 OK");
    assert_eq!(
        body,
        json!({"status": "success", "data": {"resultType": "vector",
            "result": [{"metric": {}, "value": [4_000_000_000.0, "2"]}]}})
    );
    // Without `time`, the relay's clock; never a read of the engine.
    let (_, body) = ask(
        &logs,
        "/loki/api/v1/query",
        &format!("query={}", encoded("vector(1)+vector(1)")),
    )
    .await;
    assert_eq!(body["data"]["result"][0]["value"][1], "2");
    assert!(seen.lock().expect("seen").is_empty());
    // Other metric queries keep their empty answer.
    let (_, body) = ask(
        &logs,
        "/loki/api/v1/query",
        &format!("query={}", encoded("count_over_time({service=\"x\"}[1m])")),
    )
    .await;
    assert_eq!(body["data"]["result"], json!([]));
}
