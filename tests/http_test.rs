//! HTTP builtins: http_get, http_post, http_status.
//! Transport is the system curl executable; these tests run against a
//! local 127.0.0.1 server only (no external network). If curl is not
//! installed the native tests skip, matching the runtime behavior of
//! failing requests as "" / status 0.

use nexa::{analyze_source, compile_to_assembly_for_target, compile_to_binary, Target};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

static NEXT: AtomicUsize = AtomicUsize::new(0);

fn curl_available() -> bool {
    Command::new("curl")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// One-request-at-a-time HTTP/1.1 server on an ephemeral port.
fn start_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            // Read headers, then the Content-Length body.
            let header_end = loop {
                match stream.read(&mut chunk) {
                    Ok(0) => break None,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if let Some(pos) = buf
                            .windows(4)
                            .position(|w| w == b"\r\n\r\n")
                        {
                            break Some(pos + 4);
                        }
                    }
                    Err(_) => break None,
                }
            };
            let header_end = match header_end {
                Some(p) => p,
                None => continue,
            };
            let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
            let content_length: usize = head
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    if k.eq_ignore_ascii_case("content-length") {
                        v.trim().parse().ok()
                    } else {
                        None
                    }
                })
                .unwrap_or(0);
            while buf.len() < header_end + content_length {
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    Err(_) => break,
                }
            }
            let body = &buf[header_end..];
            let request_line = head.lines().next().unwrap_or("");
            let (status, extra, payload): (&str, String, Vec<u8>) =
                if request_line.starts_with("GET /hello") {
                    ("200 OK", String::new(), br#"{"msg":"hello","n":42}"#.to_vec())
                } else if request_line.starts_with("GET /headers") {
                    let get = |name: &str| {
                        head.lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.eq_ignore_ascii_case(name) {
                                    Some(v.trim().to_string())
                                } else {
                                    None
                                }
                            })
                            .unwrap_or_default()
                    };
                    (
                        "200 OK",
                        String::new(),
                        format!(
                            "auth=[{}] custom=[{}] empty=[{}] has_empty={}",
                            get("authorization"),
                            get("x-custom"),
                            get("x-empty"),
                            head.to_lowercase().contains("x-empty:")
                        )
                        .into_bytes(),
                    )
                } else if request_line.starts_with("POST /echo") {
                    let ct = if head.to_lowercase().contains("content-type: application/json") {
                        "application/json"
                    } else if head.to_lowercase().contains("content-type: text/plain") {
                        "text/plain"
                    } else {
                        "other"
                    };
                    (
                        "201 Created",
                        String::new(),
                        format!(
                            "{{\"echo\":{},\"ct\":\"{}\"}}",
                            String::from_utf8_lossy(body),
                            ct
                        )
                        .into_bytes(),
                    )
                } else if request_line.starts_with("GET /redir") {
                    (
                        "302 Found",
                        "Location: /hello\r\n".to_string(),
                        Vec::new(),
                    )
                } else if request_line.starts_with("GET /tofile") {
                    (
                        "302 Found",
                        "Location: file:///etc/passwd\r\n".to_string(),
                        Vec::new(),
                    )
                } else {
                    (
                        "404 Not Found",
                        String::new(),
                        br#"{"error":"not found"}"#.to_vec(),
                    )
                };
            let response = format!(
                "HTTP/1.1 {}\r\nContent-Type: application/json\r\n{}Content-Length: {}\r\nConnection: close\r\n\r\n",
                status,
                extra,
                payload.len()
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.write_all(&payload);
            let _ = stream.flush();
        }
    });
    port
}

fn run_native(name: &str, source: &str) -> Output {
    let dir = PathBuf::from(format!(
        "target/http-tests/{}-{}-{}",
        name,
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("program");
    compile_to_binary(&format!("{}.nexa", name), source, bin.to_str().unwrap())
        .unwrap_or_else(|e| panic!("compilation failed for {}:\n{}", name, e));
    let output = Command::new(fs::canonicalize(&bin).unwrap())
        .current_dir(&dir)
        .env_remove("http_proxy")
        .env_remove("https_proxy")
        .env_remove("HTTP_PROXY")
        .env_remove("HTTPS_PROXY")
        .env("no_proxy", "127.0.0.1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("execute binary");
    let _ = fs::remove_dir_all(&dir);
    output
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).to_string()
}

#[test]
fn http_get_post_and_status() {
    if !curl_available() {
        return;
    }
    let port = start_server();
    let source = format!(
        r#"
print(http_status())
var body = http_get("http://127.0.0.1:{port}/hello")
print(body)
print(http_status())
print(json_get_string(body, "msg"))
print(json_get_int(body, "n"))
var posted = http_post("http://127.0.0.1:{port}/echo", "{{\"x\":1}}")
print(posted)
print(http_status())
var missing = http_get("http://127.0.0.1:{port}/nope")
print(missing)
print(http_status())
var redir = http_get("http://127.0.0.1:{port}/redir")
print(json_get_string(redir, "msg"))
print(http_status())
"#
    );
    let out = run_native("get_post", &source);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout(&out),
        "0\n{\"msg\":\"hello\",\"n\":42}\n200\nhello\n42\n\
         {\"echo\":{\"x\":1},\"ct\":\"application/json\"}\n201\n\
         {\"error\":\"not found\"}\n404\nhello\n200\n"
    );
}

#[test]
fn http_failures_are_values() {
    if !curl_available() {
        return;
    }
    let port = start_server();
    // A port with nothing listening.
    let dead = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = dead.local_addr().unwrap().port();
    drop(dead);
    let source = format!(
        r#"
var a = http_get("file:///etc/passwd")
print(len(a))
print(http_status())
var b = http_get("http://127.0.0.1:{port}/tofile")
print(len(b))
print(http_status())
var c = http_get("http://127.0.0.1:{dead_port}/hello")
print(len(c))
print(http_status())
var d = http_get("http://127.0.0.1:{port}/hello\"; rm -rf / #")
print(len(d))
print(http_status())
var e = http_get("ftp://127.0.0.1:{port}/hello")
print(len(e))
print(http_status())
var f = http_get("https://user:pass@127.0.0.1:{port}/hello")
print(len(f))
print(http_status())
"#
    );
    let out = run_native("failures", &source);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "0\n0\n0\n0\n0\n0\n0\n0\n0\n0\n0\n0\n");
}

#[test]
fn rejects_misuse() {
    for source in [
        "print(http_get())",
        "print(http_get(1))",
        "print(http_post(\"https://example.com\"))",
        "print(http_get_headers(\"https://example.com\"))",
        "print(http_get_headers(\"https://example.com\", \"Authorization: Bearer x\"))",
        "print(http_post_headers(\"https://example.com\", \"{}\"))",
        "print(http_post_headers(\"https://example.com\", \"{}\", [1]))",
        "print(http_status(1))",
        "action http_get(url) {\n    return url\n}\nprint(http_get(\"x\"))",
    ] {
        let result = analyze_source("test.nexa", source);
        assert!(
            result.is_err(),
            "Expected semantic error, but source was accepted:\n{}",
            source
        );
    }
}

#[test]
fn all_targets_emit_runtime_calls() {
    let source = r#"
print(http_get("https://example.com"))
print(http_post("https://example.com", "{}"))
print(http_get_headers("https://example.com", ["Authorization: Bearer x"]))
print(http_post_headers("https://example.com", "{}", []))
print(http_status())
"#;
    for target in [
        Target::X86_64,
        Target::Aarch64,
        Target::Win64,
        Target::Macos,
        Target::MacosArm,
    ] {
        let asm = compile_to_assembly_for_target("test.nexa", source, target)
            .unwrap_or_else(|e| panic!("{:?} failed: {}", target, e));
        for name in [
            "__nexa_http_get",
            "__nexa_http_post",
            "__nexa_http_get_headers",
            "__nexa_http_post_headers",
            "__nexa_http_status",
        ] {
            assert!(asm.contains(name), "{:?} missing {} call", target, name);
        }
    }
}

#[test]
fn http_headers_are_sent() {
    if !curl_available() {
        return;
    }
    let port = start_server();
    let source = format!(
        r#"
var headers = []
append(headers, "Authorization: Bearer token123")
append(headers, "X-Custom: hello")
append(headers, "X-Empty:")
print(http_get_headers("http://127.0.0.1:{port}/headers", headers))
print(http_status())
print(http_get_headers("http://127.0.0.1:{port}/headers", ["Authorization: Bearer lit"]))
print(http_get_headers("http://127.0.0.1:{port}/hello", []))
print(http_status())
var plain = http_post_headers("http://127.0.0.1:{port}/echo", "hi", ["Content-Type: text/plain", "Authorization: Bearer t"])
print(plain)
print(http_status())
var json = http_post_headers("http://127.0.0.1:{port}/echo", "{{\"x\":2}}", ["Authorization: Bearer t"])
print(json)
var max = []
var i = 0
while i < 64 {{
    append(max, "X-A: 1")
    i = i + 1
}}
print(len(http_get_headers("http://127.0.0.1:{port}/hello", max)))
print(http_status())
"#
    );
    let out = run_native("headers", &source);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout(&out),
        "auth=[Bearer token123] custom=[hello] empty=[] has_empty=true\n200\n\
         auth=[Bearer lit] custom=[] empty=[] has_empty=false\n\
         {\"msg\":\"hello\",\"n\":42}\n200\n\
         {\"echo\":hi,\"ct\":\"text/plain\"}\n201\n\
         {\"echo\":{\"x\":2},\"ct\":\"application/json\"}\n22\n200\n"
    );
}

#[test]
fn http_wrapper_action_with_headers() {
    if !curl_available() {
        return;
    }
    let port = start_server();
    let source = format!(
        r#"
action fetch(url, headers) {{
    return http_get_headers(url, headers)
}}
print(fetch("http://127.0.0.1:{port}/headers", ["Authorization: Bearer wrapped"]))
print(http_status())
"#
    );
    let out = run_native("headers_wrapper", &source);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        stdout(&out),
        "auth=[Bearer wrapped] custom=[] empty=[] has_empty=false\n200\n"
    );
}

#[test]
fn http_invalid_headers_are_refused() {
    if !curl_available() {
        return;
    }
    let port = start_server();
    // Every call below must fail as "" / status 0 without sending:
    // CRLF injection, bad name, missing colon, framing header,
    // duplicate Content-Type, too many headers, oversize value,
    // oversize total, oversize name.
    let source = format!(
        r#"
var a = http_get_headers("http://127.0.0.1:{port}/headers", ["X-A: ok\r\nInjected: evil"])
print(len(a))
print(http_status())
var b = http_get_headers("http://127.0.0.1:{port}/headers", ["Bad Name: x"])
print(len(b))
print(http_status())
var c = http_get_headers("http://127.0.0.1:{port}/headers", ["NoColonHere"])
print(len(c))
print(http_status())
var d = http_post_headers("http://127.0.0.1:{port}/echo", "hi", ["Content-Length: 999"])
print(len(d))
print(http_status())
var e = http_post_headers("http://127.0.0.1:{port}/echo", "hi", ["Content-Type: text/plain", "content-type: application/json"])
print(len(e))
print(http_status())
var many = []
var i = 0
while i < 65 {{
    append(many, "X-A: 1")
    i = i + 1
}}
var f = http_get_headers("http://127.0.0.1:{port}/headers", many)
print(len(f))
print(http_status())
var big = ""
var j = 0
while j < 900 {{
    big = big + "0123456789"
    j = j + 1
}}
var g = http_get_headers("http://127.0.0.1:{port}/headers", ["X-Big: " + big])
print(len(g))
print(http_status())
var chunk = ""
var q = 0
while q < 700 {{
    chunk = chunk + "0123456789"
    q = q + 1
}}
var total = []
var k = 0
while k < 5 {{
    append(total, "X-T: " + chunk)
    k = k + 1
}}
var h = http_get_headers("http://127.0.0.1:{port}/headers", total)
print(len(h))
print(http_status())
var name = ""
var m = 0
while m < 20 {{
    name = name + "0123456789"
    m = m + 1
}}
var n = http_get_headers("http://127.0.0.1:{port}/headers", [name + ": v"])
print(len(n))
print(http_status())
"#
    );
    let out = run_native("headers_invalid", &source);
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(stdout(&out), "0\n0\n".repeat(9));
}
