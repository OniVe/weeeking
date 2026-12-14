//! Mock-сюита: HTTP-слой сервера против локального эмулятора Weeek API.
//! Ни сети, ни токенов: ответы синтетические, формы — по мотивам реальных.

mod common;

use common::{McpClient, result_text, tool_names};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct Canned {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    disposition: Option<String>,
    retry_after: Option<String>,
    delay_ms: u64,
    /// true — ответ без Content-Length (chunked transfer).
    chunked: bool,
}

impl Canned {
    fn json(body: &str) -> Self {
        Self {
            status: 200,
            content_type: "application/json",
            body: body.as_bytes().to_vec(),
            disposition: None,
            retry_after: None,
            delay_ms: 0,
            chunked: false,
        }
    }

    fn status_json(status: u16, body: &str) -> Self {
        Self {
            status,
            ..Self::json(body)
        }
    }

    fn bytes(body: Vec<u8>) -> Self {
        Self {
            status: 200,
            content_type: "application/octet-stream",
            body,
            disposition: None,
            retry_after: None,
            delay_ms: 0,
            chunked: false,
        }
    }
}

struct MockServer {
    addr: String,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    times: Arc<Mutex<Vec<Instant>>>,
}

impl MockServer {
    fn start(script: Vec<Canned>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("mock listener");
        let addr = format!("http://{}", listener.local_addr().expect("mock addr"));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let times = Arc::new(Mutex::new(Vec::new()));
        let queue: Arc<Mutex<VecDeque<Canned>>> = Arc::new(Mutex::new(script.into()));
        {
            let requests = requests.clone();
            let times = times.clone();
            let queue = queue.clone();
            thread::spawn(move || {
                for incoming in listener.incoming() {
                    let Ok(stream) = incoming else { continue };
                    let requests = requests.clone();
                    let times = times.clone();
                    let queue = queue.clone();
                    // Поток на соединение: параллельные запросы (tokio::join!)
                    // обслуживаются независимо — без общих пулов и без keep-alive.
                    thread::spawn(move || handle_connection(stream, requests, times, queue));
                }
            });
        }
        Self {
            addr,
            requests,
            times,
        }
    }

    fn requests(&self) -> Vec<(String, String)> {
        self.requests.lock().unwrap().clone()
    }

    /// Когда пришли HTTP-запросы (для проверок троттлинга).
    fn request_times(&self) -> Vec<Instant> {
        self.times.lock().unwrap().clone()
    }

    fn client(&self, extra_env: &[(&str, &str)]) -> McpClient {
        let mut env = vec![
            ("WEEEK_API_TOKEN", "test-token"),
            ("WEEEK_BASE_URL", self.addr.as_str()),
        ];
        env.extend_from_slice(extra_env);
        McpClient::start(&env)
    }
}

/// Обслуживает одно соединение: читает запрос, отдаёт следующий сценарный ответ.
fn handle_connection(
    mut stream: TcpStream,
    requests: Arc<Mutex<Vec<(String, String)>>>,
    times: Arc<Mutex<Vec<Instant>>>,
    queue: Arc<Mutex<VecDeque<Canned>>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_nodelay(true);
    let Ok(reader_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(reader_stream);

    let mut request_line = String::new();
    if reader.read_line(&mut request_line).is_err() || request_line.trim().is_empty() {
        return;
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let url = parts.next().unwrap_or_default().to_string();

    let mut content_length = 0usize;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header).is_err() {
            return;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        let lower = header.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    if content_length > 0 {
        let mut body = vec![0u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
    }

    requests.lock().unwrap().push((method, url));
    times.lock().unwrap().push(Instant::now());

    let canned = queue.lock().unwrap().pop_front();
    let Some(item) = canned else {
        let _ = write_response(
            &mut stream,
            500,
            "text/plain",
            b"no script",
            None,
            None,
            false,
        );
        return;
    };
    if item.delay_ms > 0 {
        thread::sleep(Duration::from_millis(item.delay_ms));
    }
    let _ = write_response(
        &mut stream,
        item.status,
        item.content_type,
        &item.body,
        item.disposition.as_deref(),
        item.retry_after.as_deref(),
        item.chunked,
    );
}

#[allow(clippy::too_many_arguments)]
fn write_response(
    stream: &mut TcpStream,
    status: u16,
    content_type: &str,
    body: &[u8],
    disposition: Option<&str>,
    retry_after: Option<&str>,
    chunked: bool,
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {}\r\n", reason_phrase(status));
    head.push_str(&format!("Content-Type: {content_type}\r\n"));
    if let Some(disposition) = disposition {
        head.push_str(&format!("Content-Disposition: {disposition}\r\n"));
    }
    if let Some(retry_after) = retry_after {
        head.push_str(&format!("Retry-After: {retry_after}\r\n"));
    }
    if !chunked {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        401 => "Unauthorized",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

#[test]
fn success_envelope_shapes() {
    let server = MockServer::start(vec![
        Canned::json(r#"{"success":true,"task":{"id":1,"title":"Demo","completed":false}}"#),
        Canned::json(r#"{"success":true,"comments":[{"id":10,"markdown":"привет"}]}"#),
    ]);
    let mut client = server.client(&[]);

    let call = client.call_tool("weeek_get_task", json!({ "taskId": 1 }));
    assert_ne!(call["isError"], true, "expected success: {call}");
    let text = result_text(&call);
    assert!(
        text.contains("\"task\"") && text.contains("привет"),
        "task and comments must be merged: {text}"
    );

    let requests = server.requests();
    assert!(
        requests
            .iter()
            .any(|(method, url)| method == "GET" && url == "/tm/tasks/1"),
        "task request must reach the mock: {requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|(_, url)| url.starts_with("/tm/tasks/1/comments") && url.contains("limit=20")),
        "comments request must carry pagination: {requests:?}"
    );
}

#[test]
fn http_error_body_is_capped() {
    let body = "x".repeat(5000);
    let server = MockServer::start(vec![Canned::status_json(500, &body)]);
    let mut client = server.client(&[]);

    let call = client.call_tool("weeek_get_task", json!({ "taskId": 1 }));
    assert_eq!(call["isError"], true, "500 must map to isError: {call}");
    let text = result_text(&call);
    assert!(text.contains("HTTP 500"), "status must be visible: {text}");
    assert!(
        text.contains("обрезано"),
        "oversized error body must be capped: {text}"
    );
    assert!(
        text.chars().count() < 2600,
        "capped error text must stay small, got {} chars",
        text.chars().count()
    );
}

#[test]
fn timeout_is_reported() {
    let server = MockServer::start(vec![Canned {
        delay_ms: 1500,
        ..Canned::json("{}")
    }]);
    // Таймауты не ретраятся даже с дефолтными повторами: одна попытка, одна ошибка.
    let mut client = server.client(&[("WEEEK_TIMEOUT_MS", "300")]);

    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_eq!(call["isError"], true, "timeout must map to isError: {call}");
    let text = result_text(&call);
    assert!(
        text.contains("таймаут") || text.contains("Сетевая ошибка"),
        "timeout must be reported: {text}"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "таймаут израсходовал бюджет запроса — повтор не делается"
    );
}

#[test]
fn big_response_is_truncated() {
    let items: Vec<Value> = (0..200)
        .map(|index| json!({ "id": index, "title": "a".repeat(30) }))
        .collect();
    let body = json!({ "tasks": items }).to_string();
    let server = MockServer::start(vec![Canned::json(&body)]);
    let mut client = server.client(&[("WEEEK_MAX_RESPONSE_CHARS", "1200")]);

    let call = client.call_tool("weeek_search_tasks", json!({ "perPage": 50 }));
    assert_ne!(call["isError"], true, "search must succeed: {call}");
    let text = result_text(&call);
    assert!(
        text.contains("обрезан"),
        "oversized response must carry the truncation marker"
    );
}

#[test]
fn attachment_filename_is_sanitized() {
    let server = MockServer::start(vec![Canned {
        disposition: Some("attachment; filename=\"CON\"".to_string()),
        ..Canned::bytes(b"hello".to_vec())
    }]);
    let mut client = server.client(&[]);

    let call = client.call_tool("weeek_download_attachment", json!({ "fileId": "f1" }));
    assert_ne!(call["isError"], true, "download must succeed: {call}");
    let text = result_text(&call);
    let parsed: Value = serde_json::from_str(&text).expect("download result must be JSON");
    let file_path = parsed["filePath"].as_str().expect("filePath").to_string();
    assert!(
        file_path.ends_with("_CON"),
        "reserved device name must be prefixed: {file_path}"
    );
    assert!(
        server
            .requests()
            .iter()
            .any(|(_, url)| url == "/ws/attachments/f1"),
        "attachment request path must match the spec"
    );
    let _ = std::fs::remove_file(file_path);
}

#[test]
fn attachment_over_limit_is_rejected() {
    let server = MockServer::start(vec![Canned::bytes(vec![b'x'; 3000])]);
    let mut client = server.client(&[("WEEEK_MAX_ATTACHMENT_BYTES", "1024")]);

    let call = client.call_tool("weeek_download_attachment", json!({ "fileId": "big" }));
    assert_eq!(
        call["isError"], true,
        "oversized attachment must fail: {call}"
    );
    let text = result_text(&call);
    assert!(
        text.contains("лимита"),
        "limit violation must be explained: {text}"
    );
}

#[test]
fn attachment_stream_cap_without_content_length() {
    let server = MockServer::start(vec![Canned {
        chunked: true,
        ..Canned::bytes(vec![b'x'; 3000])
    }]);
    let mut client = server.client(&[("WEEEK_MAX_ATTACHMENT_BYTES", "1024")]);

    let call = client.call_tool("weeek_download_attachment", json!({ "fileId": "chunked" }));
    assert_eq!(call["isError"], true, "chunked overrun must fail: {call}");
    let text = result_text(&call);
    assert!(
        text.contains("превысило лимит"),
        "streaming cap must be reported: {text}"
    );
}

#[test]
fn english_texts_follow_weeek_lang() {
    // Обрезка большого ответа.
    let items: Vec<Value> = (0..200)
        .map(|index| json!({ "id": index, "title": "a".repeat(30) }))
        .collect();
    let body = json!({ "tasks": items }).to_string();
    let server = MockServer::start(vec![Canned::json(&body)]);
    let mut client = server.client(&[("WEEEK_MAX_RESPONSE_CHARS", "1200"), ("WEEEK_LANG", "en")]);

    let call = client.call_tool("weeek_search_tasks", json!({ "perPage": 50 }));
    let text = result_text(&call);
    assert!(
        text.contains("response truncated"),
        "en truncation marker: {text}"
    );
    assert!(!text.contains("обрезан"), "no Russian leftovers: {text}");

    // Ошибка API и обрезка её тела.
    let server = MockServer::start(vec![Canned::status_json(500, &"x".repeat(5000))]);
    let mut client = server.client(&[("WEEEK_LANG", "en")]);

    let call = client.call_tool("weeek_get_task", json!({ "taskId": 1 }));
    let text = result_text(&call);
    assert!(
        text.contains("Weeek API error (HTTP 500)"),
        "en api error: {text}"
    );
    assert!(text.contains("[truncated]"), "en cap marker: {text}");
    assert!(!text.contains("обрезано"), "no Russian leftovers: {text}");

    // Лимит вложения.
    let server = MockServer::start(vec![Canned::bytes(vec![b'x'; 3000])]);
    let mut client = server.client(&[("WEEEK_MAX_ATTACHMENT_BYTES", "1024"), ("WEEEK_LANG", "en")]);

    let call = client.call_tool("weeek_download_attachment", json!({ "fileId": "big" }));
    assert_eq!(
        call["isError"], true,
        "oversized attachment must fail: {call}"
    );
    let text = result_text(&call);
    assert!(
        text.contains("larger than the limit"),
        "en attachment limit: {text}"
    );

    // Сетевая ошибка/таймаут.
    let server = MockServer::start(vec![Canned {
        delay_ms: 1500,
        ..Canned::json("{}")
    }]);
    let mut client = server.client(&[("WEEEK_TIMEOUT_MS", "300"), ("WEEEK_LANG", "en")]);

    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_eq!(call["isError"], true, "timeout must fail: {call}");
    let text = result_text(&call);
    assert!(
        text.contains("Network error or timeout"),
        "en network error: {text}"
    );
    assert!(
        !text.contains("Сетевая ошибка"),
        "no Russian leftovers: {text}"
    );
}

#[test]
fn boolean_query_is_serialized_as_bit() {
    // Weeek API принимает булевы query-параметры только как 1/0.
    let server = MockServer::start(vec![
        Canned::json(r#"{"tasks":[]}"#),
        Canned::json(r#"{"tasks":[]}"#),
    ]);
    let mut client = server.client(&[]);

    let call = client.call_tool(
        "weeek_search_tasks",
        json!({ "completed": false, "perPage": 3 }),
    );
    assert_ne!(call["isError"], true, "search must succeed: {call}");
    let requests = server.requests();
    assert!(
        requests.iter().any(|(_, url)| url.contains("completed=0")),
        "false must go as 0: {requests:?}"
    );

    let call = client.call_tool("weeek_search_tasks", json!({ "completed": true }));
    assert_ne!(call["isError"], true, "search must succeed: {call}");
    let requests = server.requests();
    assert!(
        requests.iter().any(|(_, url)| url.contains("completed=1")),
        "true must go as 1: {requests:?}"
    );
}

#[test]
fn unauthorized_is_reported() {
    let server = MockServer::start(vec![Canned::status_json(
        401,
        r#"{"message":"Unauthorized"}"#,
    )]);
    let mut client = server.client(&[]);

    let call = client.call_tool("weeek_get_task", json!({ "taskId": 1 }));
    assert_eq!(call["isError"], true, "401 must map to isError: {call}");
    let text = result_text(&call);
    assert!(text.contains("HTTP 401"), "status must be visible: {text}");
}

#[test]
fn retry_on_429_then_success() {
    let server = MockServer::start(vec![
        Canned::status_json(429, r#"{"message":"rate limited"}"#),
        Canned::json(r#"{"success":true,"comments":[]}"#),
    ]);
    let mut client = server.client(&[("WEEEK_RETRY_BASE_MS", "10")]);

    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_ne!(
        call["isError"], true,
        "после 429 запрос должен повториться: {call}"
    );
    assert_eq!(server.requests().len(), 2, "ровно один повтор");
}

#[test]
fn retry_after_header_is_honored() {
    let server = MockServer::start(vec![
        Canned {
            retry_after: Some("1".to_string()),
            ..Canned::status_json(429, "{}")
        },
        Canned::json(r#"{"success":true,"comments":[]}"#),
    ]);
    let mut client = server.client(&[("WEEEK_RETRY_BASE_MS", "10")]);

    let started = Instant::now();
    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_ne!(call["isError"], true);
    assert!(
        started.elapsed() >= Duration::from_millis(700),
        "Retry-After: 1 должен задержать повтор (~1 с), а не бэкофф 10 мс: {:?}",
        started.elapsed()
    );
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn get_retries_on_503_then_succeeds() {
    let server = MockServer::start(vec![
        Canned::status_json(503, "oops"),
        Canned::json(r#"{"success":true,"comments":[]}"#),
    ]);
    let mut client = server.client(&[("WEEEK_RETRY_BASE_MS", "10")]);

    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_ne!(
        call["isError"], true,
        "GET должен повториться после 503: {call}"
    );
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn post_is_not_retried_on_5xx() {
    let server = MockServer::start(vec![Canned::status_json(500, "boom")]);
    let mut client = server.client(&[("READ_ONLY", "false"), ("WEEEK_RETRY_BASE_MS", "10")]);

    let call = client.call_tool("weeek_create_task", json!({ "title": "t", "projectId": 1 }));
    assert_eq!(
        call["isError"], true,
        "500 на POST — ошибка без повторов: {call}"
    );
    assert_eq!(server.requests().len(), 1, "POST не повторяем при 5xx");
    assert!(result_text(&call).contains("HTTP 500"));
}

#[test]
fn retries_are_exhausted() {
    let server = MockServer::start(vec![
        Canned::status_json(503, "a"),
        Canned::status_json(503, "b"),
        Canned::status_json(503, "c"),
    ]);
    let mut client = server.client(&[("WEEEK_RETRY_MAX", "2"), ("WEEEK_RETRY_BASE_MS", "10")]);

    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_eq!(call["isError"], true);
    assert_eq!(server.requests().len(), 3, "1 попытка + 2 ретрая");
    assert!(result_text(&call).contains("HTTP 503"));
}

#[test]
fn debug_log_lines_are_emitted() {
    let server = MockServer::start(vec![Canned::json(r#"{"success":true,"comments":[]}"#)]);
    let mut client = server.client(&[("WEEEK_LOG", "debug")]);

    let call = client.call_tool("weeek_list_comments", json!({ "taskId": 1 }));
    assert_ne!(call["isError"], true);
    assert!(
        client.wait_for_stderr("GET /tm/tasks/1/comments", Duration::from_millis(2000)),
        "debug-лог должен содержать метод и путь: {}",
        client.stderr_snapshot()
    );
    let log = client.stderr_snapshot();
    assert!(log.contains("-> 200"), "в логе должен быть статус: {log}");
    assert!(
        !log.contains("test-token"),
        "токен не должен попадать в логи: {log}"
    );
}

#[test]
fn compact_strips_nulls_and_empties() {
    let server = MockServer::start(vec![
        Canned::json(
            r#"{"success":true,"task":{"id":1,"title":"T","description":"","assignees":[],"customFields":{},"dueDate":null,"completed":false}}"#,
        ),
        Canned::json(r#"{"success":true,"comments":[]}"#),
    ]);
    let mut client = server.client(&[]);

    let call = client.call_tool("weeek_get_task", json!({ "taskId": 1, "compact": true }));
    assert_ne!(call["isError"], true, "compact call must succeed: {call}");
    let parsed: Value = serde_json::from_str(&result_text(&call)).expect("json");
    // Ответ get_task — сырой конверт API: {"task": {"success": true, "task": {...}}}.
    let task = &parsed["task"]["task"];
    assert_eq!(task["completed"], false, "false не должен исчезать");
    assert!(task.get("dueDate").is_none(), "null убран: {task}");
    assert!(task.get("description").is_none(), "пустая строка убрана");
    assert!(task.get("assignees").is_none(), "пустой массив убран");
    assert!(task.get("customFields").is_none(), "пустой объект убран");
}

#[test]
fn fetch_all_pages_are_merged() {
    let server = MockServer::start(vec![
        Canned::json(r#"{"tasks":[{"id":1}],"hasMore":true}"#),
        Canned::json(r#"{"tasks":[{"id":2}],"hasMore":false}"#),
    ]);
    let mut client = server.client(&[]);

    let call = client.call_tool(
        "weeek_search_tasks",
        json!({ "fetchAll": true, "perPage": 1 }),
    );
    assert_ne!(call["isError"], true, "fetchAll must succeed: {call}");
    let parsed: Value = serde_json::from_str(&result_text(&call)).expect("json");
    assert_eq!(parsed["tasks"], json!([{ "id": 1 }, { "id": 2 }]));
    assert_eq!(parsed["truncated"], false);
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[1].1.contains("offset=1"),
        "вторая страница с offset=1: {requests:?}"
    );
}

#[test]
fn fetch_all_respects_max_items() {
    let server = MockServer::start(vec![Canned::json(
        r#"{"tasks":[{"id":1},{"id":2},{"id":3}],"hasMore":true}"#,
    )]);
    let mut client = server.client(&[]);

    let call = client.call_tool(
        "weeek_search_tasks",
        json!({ "fetchAll": true, "maxItems": 2 }),
    );
    assert_ne!(call["isError"], true);
    let parsed: Value = serde_json::from_str(&result_text(&call)).expect("json");
    assert_eq!(parsed["tasks"], json!([{ "id": 1 }, { "id": 2 }]));
    assert_eq!(parsed["truncated"], true, "потолок достигнут — truncated");
    assert_eq!(
        server.requests().len(),
        1,
        "потолок достигнут на первой странице"
    );
}

#[test]
fn fetch_all_without_has_more_stops_on_partial_page() {
    // API не отдал hasMore: полная страница — идём дальше, неполная — стоп.
    let server = MockServer::start(vec![
        Canned::json(r#"{"tasks":[{"id":1}]}"#),
        Canned::json(r#"{"tasks":[]}"#),
    ]);
    let mut client = server.client(&[]);

    let call = client.call_tool(
        "weeek_search_tasks",
        json!({ "fetchAll": true, "perPage": 1 }),
    );
    assert_ne!(call["isError"], true);
    let parsed: Value = serde_json::from_str(&result_text(&call)).expect("json");
    assert_eq!(parsed["tasks"], json!([{ "id": 1 }]));
    assert_eq!(parsed["truncated"], false, "естественный конец, не потолок");
    assert_eq!(
        server.requests().len(),
        2,
        "неполная страница завершает сбор"
    );
}

#[test]
fn fetch_all_comments_merges_pages() {
    let server = MockServer::start(vec![
        Canned::json(r#"{"success":true,"comments":[{"id":1}],"hasMore":true}"#),
        Canned::json(r#"{"success":true,"comments":[{"id":2}],"hasMore":false}"#),
    ]);
    let mut client = server.client(&[]);

    let call = client.call_tool(
        "weeek_list_comments",
        json!({ "taskId": 5, "fetchAll": true, "limit": 1 }),
    );
    assert_ne!(call["isError"], true);
    let parsed: Value = serde_json::from_str(&result_text(&call)).expect("json");
    assert_eq!(parsed["comments"], json!([{ "id": 1 }, { "id": 2 }]));
    assert_eq!(parsed["truncated"], false);
    assert_eq!(server.requests().len(), 2);
}

#[test]
fn resources_read_from_context_cache() {
    // Пять запросов контекста приходят параллельно — отдаём одинаковые конверты,
    // чтобы результат не зависел от порядка доставки.
    let full = r#"{"success":true,"user":{"id":"u1","firstName":"Test"},"workspace":{"id":1,"title":"WS"},"members":[{"id":"m1"}],"tags":[{"id":2}],"projects":[{"id":7,"name":"P"}]}"#;
    let server = MockServer::start(vec![
        Canned::json(full),
        Canned::json(full),
        Canned::json(full),
        Canned::json(full),
        Canned::json(full),
    ]);
    let mut client = server.client(&[]);

    let resources = client.list_resources();
    assert_eq!(resources.len(), 2, "ресурсы: {resources:?}");
    assert!(resources.iter().any(|r| r["uri"] == "weeek://me"));

    let me = client.read_resource("weeek://me");
    let text = me["contents"][0]["text"].as_str().expect("text");
    assert!(text.contains("u1"), "user JSON: {text}");

    // Контекст закэширован: второе чтение не ходит в сеть.
    let projects = client.read_resource("weeek://projects");
    let text = projects["contents"][0]["text"].as_str().expect("text");
    assert!(text.contains("\"id\": 7"), "projects JSON: {text}");
    assert_eq!(
        server.requests().len(),
        5,
        "контекст закэширован после первого чтения"
    );
}

/// Действия (`action`-enum) админ-группы из tools/list.
fn tool_actions(tools: &[Value], name: &str) -> Vec<String> {
    tools
        .iter()
        .find(|tool| tool["name"] == name)
        .map(|tool| {
            tool["inputSchema"]["properties"]["action"]["enum"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .unwrap_or_default()
        .into_iter()
        .filter_map(|value| value.as_str().map(str::to_string))
        .collect()
}

#[test]
fn deny_actions_hide_and_reject() {
    let server = MockServer::start(vec![]);
    let mut client = server.client(&[
        ("READ_ONLY", "false"),
        ("WEEEK_DENY_ACTIONS", "delete-*,get-workspace-members"),
    ]);

    let tools = client.list_tools();
    let names = tool_names(&tools);
    assert!(
        !names.contains(&"weeek_delete_comment".to_string()),
        "denied write tool must be hidden: {names:?}"
    );
    assert!(
        !names.contains(&"weeek_context".to_string()),
        "context needs get-workspace-members, must be hidden: {names:?}"
    );
    assert!(names.contains(&"weeek_search_tasks".to_string()));

    let actions = tool_actions(&tools, "weeek_tags");
    assert!(
        !actions.contains(&"delete-tag".to_string()),
        "denied action must not be advertised: {actions:?}"
    );
    assert!(actions.contains(&"get-tag".to_string()));

    let call = client.call_tool(
        "weeek_tags",
        json!({ "action": "delete-tag", "params": { "id": 1 } }),
    );
    assert_eq!(
        call["isError"], true,
        "denied action must be rejected on call: {call}"
    );
    let text = result_text(&call);
    assert!(
        text.contains("недоступна"),
        "typed policy error expected: {text}"
    );

    let response = client.request("resources/read", json!({ "uri": "weeek://me" }));
    let message = response["error"]["message"].as_str().unwrap_or_default();
    assert!(
        message.contains("запрещена политикой доступа"),
        "resource read must be blocked by the policy: {response}"
    );

    assert!(
        client.list_resources().is_empty(),
        "resources must not be advertised while the context is blocked"
    );
    let prompts = client.list_prompts();
    let prompt_names: Vec<&str> = prompts
        .iter()
        .filter_map(|prompt| prompt["name"].as_str())
        .collect();
    assert_eq!(
        prompt_names,
        vec!["week-review"],
        "prompts depending on hidden tools must not be advertised: {prompts:?}"
    );
    let hidden_prompt = client.request("prompts/get", json!({ "name": "my-tasks-today" }));
    assert!(
        hidden_prompt.get("error").is_some(),
        "hidden prompt must be rejected: {hidden_prompt}"
    );
}

#[test]
fn context_extra_fetches_are_policy_guarded() {
    let full = r#"{"success":true,"user":{"id":"u1"},"workspace":{"id":1},"members":[],"tags":[],"projects":[]}"#;
    let server = MockServer::start(vec![
        Canned::json(full),
        Canned::json(full),
        Canned::json(full),
        Canned::json(full),
        Canned::json(full),
    ]);
    let mut client = server.client(&[
        ("READ_ONLY", "false"),
        ("WEEEK_DENY_ACTIONS", "get-boards,get-board-columns"),
    ]);

    let names = tool_names(&client.list_tools());
    assert!(
        names.contains(&"weeek_context".to_string()),
        "context stays visible (get-boards is only an extra fetch): {names:?}"
    );

    let call = client.call_tool("weeek_context", json!({ "projectId": 7 }));
    assert_eq!(
        call["isError"], true,
        "denied get-boards must block the projectId argument: {call}"
    );
    let text = result_text(&call);
    assert!(
        text.contains("get-boards"),
        "policy error names the op: {text}"
    );
    assert_eq!(
        server.requests().len(),
        5,
        "the boards request must not be sent: {:?}",
        server.requests()
    );

    // Контекст закэширован — второй вызов проверяет защиту board-columns без новых запросов.
    let call = client.call_tool("weeek_context", json!({ "boardId": 9 }));
    assert_eq!(call["isError"], true);
    let text = result_text(&call);
    assert!(
        text.contains("get-board-columns"),
        "policy error names the op: {text}"
    );
    assert_eq!(server.requests().len(), 5);
}

#[test]
fn allow_actions_narrow_scope() {
    let server = MockServer::start(vec![Canned::json(r#"{"success":true,"task":{"id":1}}"#)]);
    let mut client = server.client(&[
        ("READ_ONLY", "false"),
        (
            "WEEEK_ALLOW_ACTIONS",
            "get-tasks, create-task, create-task-comment",
        ),
    ]);

    let mut names = tool_names(&client.list_tools());
    names.sort();
    assert_eq!(
        names,
        vec![
            "weeek_add_comment",
            "weeek_create_task",
            "weeek_search_tasks"
        ],
        "allow-list must narrow the whole surface"
    );

    let call = client.call_tool("weeek_create_task", json!({ "title": "t", "projectId": 1 }));
    assert_ne!(call["isError"], true, "allowed write must work: {call}");

    let hidden = client.call_tool(
        "weeek_delete_comment",
        json!({ "taskId": 1, "commentId": 1 }),
    );
    assert_eq!(
        hidden["isError"], true,
        "hidden curated tool must be rejected: {hidden}"
    );
    let text = result_text(&hidden);
    assert!(
        text.contains("Неизвестный инструмент"),
        "hidden curated tool must read as unknown: {text}"
    );
}

#[test]
fn executor_profile_limits_writes() {
    let server = MockServer::start(vec![]);
    let mut client = server.client(&[("READ_ONLY", "false"), ("WEEEK_PROFILE", "executor")]);
    let tools = client.list_tools();
    let names = tool_names(&tools);

    for present in [
        "weeek_context",
        "weeek_search_tasks",
        "weeek_create_task",
        "weeek_add_comment",
    ] {
        assert!(
            names.contains(&present.to_string()),
            "executor keeps {present}: {names:?}"
        );
    }
    for hidden in [
        "weeek_update_task",
        "weeek_move_task",
        "weeek_complete_task",
        "weeek_set_task_people",
        "weeek_delete_comment",
    ] {
        assert!(
            !names.contains(&hidden.to_string()),
            "executor hides {hidden}: {names:?}"
        );
    }

    let actions = tool_actions(&tools, "weeek_tags");
    assert!(actions.contains(&"get-tag".to_string()));
    assert!(!actions.contains(&"create-tag".to_string()));
    assert!(!actions.contains(&"delete-tag".to_string()));

    let call = client.call_tool(
        "weeek_tags",
        json!({ "action": "create-tag", "params": { "title": "x" } }),
    );
    assert_eq!(
        call["isError"], true,
        "mutating grouped action must be rejected: {call}"
    );
    assert!(result_text(&call).contains("недоступна"));
}

#[test]
fn rps_limits_request_rate_and_logs_throttling() {
    // WEEEK_RPS=1: пять последовательных вызовов — интервал между HTTP-запросами ≥ 1 с.
    let script = (0..5).map(|_| Canned::json(r#"{"tasks":[]}"#)).collect();
    let server = MockServer::start(script);
    let mut client = server.client(&[("WEEEK_RPS", "1"), ("WEEEK_LOG", "debug")]);

    for _ in 0..5 {
        let call = client.call_tool("weeek_search_tasks", json!({}));
        assert_ne!(call["isError"], true, "search must succeed: {call}");
    }

    let times = server.request_times();
    assert_eq!(times.len(), 5, "five HTTP requests expected");
    for pair in times.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(
            gap >= Duration::from_millis(900),
            "1 rps pacing requires ~1 s between requests, got {gap:?}"
        );
    }
    assert!(
        client.wait_for_stderr("throttle: rps=1", Duration::from_millis(2000)),
        "debug log must report throttling: {}",
        client.stderr_snapshot()
    );
    let log = client.stderr_snapshot();
    assert!(
        log.contains("(delayed 1 of 2 requests)"),
        "debug log must count delayed requests: {log}"
    );
}

#[test]
fn rps_is_off_for_empty_or_invalid_values() {
    for value in ["", "0", "-3", "abc"] {
        let script = (0..3).map(|_| Canned::json(r#"{"tasks":[]}"#)).collect();
        let server = MockServer::start(script);
        let mut client = server.client(&[("WEEEK_RPS", value)]);

        for _ in 0..3 {
            let call = client.call_tool("weeek_search_tasks", json!({}));
            assert_ne!(call["isError"], true, "search must succeed: {call}");
        }
        let times = server.request_times();
        assert_eq!(times.len(), 3);
        let total = times[2].duration_since(times[0]);
        assert!(
            total < Duration::from_millis(1500),
            "WEEEK_RPS={value:?} must leave the baseline unthrottled, got {total:?}"
        );
    }
}

#[test]
fn rps_burst_allows_an_initial_burst() {
    // rps=1 (интервал 1 с) + burst=3: первые три запроса идут без паузы, четвёртый — с пейсингом.
    // Порог «без паузы» намеренно щедрый (<500 мс при номинальных ~1 мс), чтобы тест не мигал
    // на загруженных машинах; сломанный burst дал бы ~1 с уже на втором запросе.
    let script = (0..4).map(|_| Canned::json(r#"{"tasks":[]}"#)).collect();
    let server = MockServer::start(script);
    let mut client = server.client(&[("WEEEK_RPS", "1"), ("WEEEK_RPS_BURST", "3")]);

    for _ in 0..4 {
        let call = client.call_tool("weeek_search_tasks", json!({}));
        assert_ne!(call["isError"], true, "search must succeed: {call}");
    }

    let times = server.request_times();
    assert_eq!(times.len(), 4);
    for pair in times[..3].windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(
            gap < Duration::from_millis(500),
            "the burst must not delay the first three requests: {gap:?}"
        );
    }
    let paced = times[3].duration_since(times[2]);
    assert!(
        paced >= Duration::from_millis(900),
        "after the burst requests are paced at ~1 s, got {paced:?}"
    );
}

#[test]
fn retry_after_dominates_the_bucket() {
    // 429 c Retry-After: 1 при rps=50 (20 мс) — пауза берётся по API, а не по ведру.
    let server = MockServer::start(vec![
        Canned {
            retry_after: Some("1".to_string()),
            ..Canned::status_json(429, "{}")
        },
        Canned::json(r#"{"tasks":[]}"#),
    ]);
    let mut client = server.client(&[
        ("WEEEK_RPS", "50"),
        ("WEEEK_RPS_BURST", "1"),
        ("WEEEK_RETRY_BASE_MS", "10"),
    ]);

    let call = client.call_tool("weeek_search_tasks", json!({}));
    assert_ne!(
        call["isError"], true,
        "retry after 429 must succeed: {call}"
    );

    let times = server.request_times();
    assert_eq!(times.len(), 2);
    let gap = times[1].duration_since(times[0]);
    assert!(
        gap >= Duration::from_millis(950),
        "Retry-After must dominate the bucket interval, got {gap:?}"
    );
}
