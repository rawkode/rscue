//! Drive the binary using actual LSP frames. No editor or CUE installation
//! is required. Keep all listener tests on the loopback interface.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_rscue");
const A: &str = "file:///workspace/a.cue";
const B: &str = "file:///workspace/b.cue";

fn send(w: &mut impl Write, message: &Value) {
    let mut data = message.clone();
    data["jsonrpc"] = json!("2.0");
    let bytes = serde_json::to_vec(&data).unwrap();
    write!(
        w,
        "Content-Length: {}\r\nContent-Type: application/vscode-jsonrpc; charset=utf-8\r\n\r\n",
        bytes.len()
    )
    .unwrap();
    w.write_all(&bytes).unwrap();
    w.flush().unwrap();
}

fn receive(input: &mut impl BufRead) -> Value {
    let mut length = String::new();
    input.read_line(&mut length).unwrap();
    let len: usize = length
        .trim()
        .strip_prefix("Content-Length: ")
        .unwrap_or_else(|| panic!("{length}"))
        .parse()
        .unwrap();
    length.clear();
    input.read_line(&mut length).unwrap();
    assert_eq!(length, "\r\n");
    let mut data = vec![0; len];
    input.read_exact(&mut data).unwrap();
    serde_json::from_slice(&data).unwrap()
}

fn session(args: &[&str], requests: Vec<Value>) -> Vec<Value> {
    let mut child = Command::new(BIN)
        .args(["lsp"])
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    for req in requests {
        send(&mut input, &req);
    }
    send(&mut input, &json!({"method":"shutdown","id":"done"}));
    send(&mut input, &json!({"method":"exit"}));
    drop(input);
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut bytes = &output.stdout[..];
    let mut result = Vec::new();
    while !bytes.is_empty() {
        result.push(receive(&mut bytes));
    }
    assert_eq!(
        result.pop().unwrap(),
        json!({"jsonrpc":"2.0","id":"done","result":null})
    );
    result
}

fn initialize() -> Value {
    json!({"id":0,"method":"initialize","params":{"capabilities":{}}})
}
fn open(uri: &str, text: &str) -> Value {
    json!({"method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":"cue","text":text,"version":1}}})
}
fn at(method: &str, id: i32, uri: &str, line: usize, col: usize) -> Value {
    json!({"method":format!("textDocument/{method}"),"id":id,"params":{"textDocument":{"uri":uri},"position":{"line":line,"character":col}}})
}

#[test]
fn package_symbols_and_diagnostics_follow_open_buffers() {
    let mut rename = at("rename", 3, B, 1, 14);
    rename["params"]["newName"] = json!("value");
    let mut refs = at("references", 4, B, 1, 14);
    refs["params"]["context"] = json!({"includeDeclaration":true});
    let results = session(
        &["serve"],
        vec![
            initialize(),
            open(B, "package p\nother: data.val\n"),
            open(A, "package p\ndata: {val: 42}\n"),
            at("definition", 1, B, 1, 14),
            at("hover", 2, B, 1, 14),
            rename,
            refs,
            at("completion", 5, B, 1, 12),
            at("documentSymbol", 6, A, 0, 0),
            at("formatting", 7, A, 0, 0),
            json!({"method":"textDocument/didClose","params":{"textDocument":{"uri":A}}}),
        ],
    );
    assert_eq!(
        results[0]["result"]["capabilities"]["textDocumentSync"]["change"],
        2
    );
    assert!(
        results[1]["params"]["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("data")
    );
    assert_eq!(results[3]["params"]["diagnostics"], json!([]));
    assert_eq!(results[4]["result"][0]["uri"], A);
    assert_eq!(
        results[4]["result"][0]["range"]["start"],
        json!({"line":1,"character":7})
    );
    assert_eq!(results[5]["result"]["contents"][0]["value"], "val: 42");
    for u in [A, B] {
        assert_eq!(results[6]["result"]["changes"][u][0]["newText"], "value");
    }
    assert_eq!(results[7]["result"].as_array().unwrap().len(), 2);
    assert_eq!(results[8]["result"]["items"][0]["label"], "val");
    assert_eq!(results[9]["result"][1]["name"], "val");
    assert_eq!(
        results[10]["result"][0]["newText"],
        "package p\n\ndata: {val: 42}\n"
    );
    assert_eq!(results[11]["params"]["uri"], A);
    assert_eq!(results[12]["params"]["uri"], B);
    assert!(
        !results[12]["params"]["diagnostics"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn incremental_changes_are_atomic_and_utf16_aware() {
    let change = |v: i32, changes: Value| json!({"method":"textDocument/didChange","params":{"textDocument":{"uri":A,"version":v},"contentChanges":changes}});
    let edit = |a: i32, b: i32, s: &str| json!({"range":{"start":{"line":1,"character":a},"end":{"line":1,"character":b}},"text":s});
    let results = session(
        &[],
        vec![
            initialize(),
            open(A, "package p\r\ns:\"🦀hi\"\r\nx: s\r\n"),
            change(2, json!([edit(5, 7, "hello"), edit(3, 5, "🦀🦀")])),
            change(1, json!([{"text":"stale: false"}])),
            change(3, json!([edit(7, 12, "x"), edit(4, 5, "bad")])),
            at("hover", 1, A, 2, 3),
            at("formatting", 2, A, 0, 0),
            change(4, json!([{"text":"package p\nb: {a: }\n"}])),
            change(5, json!([{"text":"package p\nx: 1\nx: true\n"}])),
            change(6, json!([{"text":"package p\nx: true\n"}])),
        ],
    );
    assert_eq!(results[2]["params"]["version"], 2);
    assert_eq!(
        results[3]["result"]["contents"][0]["value"],
        "s:\"🦀🦀hello\""
    );
    assert!(
        results[4]["result"][0]["newText"]
            .as_str()
            .unwrap()
            .contains("\r\n")
    );
    assert_eq!(
        results[5]["params"]["diagnostics"][0]["range"]["start"]["line"],
        1
    );
    assert!(
        results[6]["params"]["diagnostics"][0]["message"]
            .as_str()
            .unwrap()
            .contains("conflicting values")
    );
    assert_eq!(results[7]["params"]["diagnostics"], json!([]));
}

#[test]
fn workspace_files_and_builtin_completions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("base.cue"), "package app\nbase: 100").unwrap();
    let root = format!("file://{}", dir.path().display());
    let uri = format!("{root}/main.cue");
    let results = session(
        &[],
        vec![
            json!({"method":"initialize","id":0,"params":{"rootUri":root}}),
            open(
                &uri,
                "package app\nimport s \"strings\"\nx: base\ny: s.ToUpper(\"x\")\n",
            ),
            at("definition", 1, &uri, 2, 5),
            at("completion", 2, &uri, 3, 6),
            json!({"id":3,"method":"workspace/symbol","params":{"query":"base"}}),
        ],
    );
    assert_eq!(results[1]["params"]["diagnostics"], json!([]));
    assert_eq!(results[2]["result"][0]["uri"], format!("{root}/base.cue"));
    assert!(
        results[3]["result"]["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["label"] == "ToUpper")
    );
    assert_eq!(results[4]["result"][0]["name"], "base");
}

#[test]
fn rejects_out_of_sequence_requests_and_unknown_methods() {
    let data = session(
        &[],
        vec![
            at("hover", 1, A, 1, 3),
            initialize(),
            initialize(),
            json!({"id":3,"method":"unknown/feature"}),
            json!({"method":"unknown/notification"}),
        ],
    );
    assert_eq!(data.len(), 4);
    assert_eq!(data[0]["error"]["code"], -32002);
    assert_eq!(data[2]["error"]["code"], -32600);
    assert_eq!(data[3]["error"]["code"], -32601);
}

struct Listener(Child);
impl Drop for Listener {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn daemon_separates_editor_sessions_and_exits_after_idle_timeout() {
    let mut server = Listener(
        Command::new(BIN)
            .args([
                "lsp",
                "serve",
                "--listen",
                "localhost:0",
                "--listen-timeout",
                "250ms",
            ])
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut line = String::new();
    let mut stderr = BufReader::new(server.0.stderr.take().unwrap());
    stderr.read_line(&mut line).unwrap();
    let addr = line.trim().split_once('(').unwrap().1.trim_end_matches(')');
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    send(&mut stream, &initialize());
    assert_eq!(receive(&mut reader)["id"], 0);
    send(&mut stream, &open(A, "package p\nsecret: 42"));
    assert_eq!(receive(&mut reader)["params"]["uri"], A);
    let results = session(
        &["--remote", addr],
        vec![
            initialize(),
            json!({"id":3,"method":"workspace/symbol","params":{"query":""}}),
        ],
    );
    assert_eq!(results[1]["result"], json!([]));
    send(&mut stream, &json!({"id":5,"method":"shutdown"}));
    assert_eq!(receive(&mut reader)["id"], 5);
    send(&mut stream, &json!({"method":"exit"}));
    let start = Instant::now();
    loop {
        if let Some(status) = server.0.try_wait().unwrap() {
            assert!(status.success());
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "daemon stayed alive"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
#[test]
fn automatic_unix_daemon_has_private_socket_and_terminates() {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let mut client = Command::new(BIN)
        .args(["lsp", "--remote=auto;test", "--remote-listen-timeout=150ms"])
        .env("XDG_RUNTIME_DIR", tmp.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = client.stdin.take().unwrap();
    let mut replies = BufReader::new(client.stdout.take().unwrap());
    send(&mut input, &initialize());
    assert_eq!(
        receive(&mut replies)["result"]["serverInfo"]["name"],
        "rscue"
    );
    let path = tmp.path().join("rscue/lsp-test.sock");
    assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    send(&mut input, &json!({"id":1,"method":"shutdown"}));
    assert_eq!(receive(&mut replies)["id"], 1);
    send(&mut input, &json!({"method":"exit"}));
    drop(input);
    assert!(client.wait().unwrap().success());
    let start = Instant::now();
    while path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "socket not cleaned up"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}
