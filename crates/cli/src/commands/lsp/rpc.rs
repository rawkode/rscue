//! Stream-safe JSON-RPC framing and LSP session state. A session belongs to
//! one editor connection, never to the daemon or an individual document.
use std::io::{self, BufRead, Read, Write};

use serde_json::{Value, json};

use super::document::Document;
use super::navigation;
use super::workspace::Workspace;

const HEADER_LIMIT: usize = 8192;
const MESSAGE_LIMIT: usize = 32 * 1024 * 1024;

fn invalid(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub(super) fn read(input: &mut impl BufRead) -> io::Result<Option<Vec<u8>>> {
    let mut remaining = HEADER_LIMIT;
    let mut size = None;
    let mut line = String::new();
    loop {
        line.clear();
        let n = input.by_ref().take(remaining as u64).read_line(&mut line)?;
        if n == 0 && remaining == HEADER_LIMIT {
            return Ok(None);
        }
        if n == 0 || n >= remaining {
            return Err(invalid("incomplete or overlong LSP header"));
        }
        remaining -= n;
        if line == "\r\n" || line == "\n" {
            break;
        }
        let (key, value) = line
            .split_once(':')
            .ok_or_else(|| invalid("malformed LSP header"))?;
        if key.eq_ignore_ascii_case("Content-Length") {
            if size.is_some() {
                return Err(invalid("duplicate LSP Content-Length"));
            }
            let len = value
                .trim()
                .parse::<usize>()
                .map_err(|_| invalid("invalid LSP Content-Length"))?;
            if len > MESSAGE_LIMIT {
                return Err(invalid("LSP message exceeds 32 MiB"));
            }
            size = Some(len);
        }
    }
    let mut data = vec![0; size.ok_or_else(|| invalid("missing LSP Content-Length"))?];
    input.read_exact(&mut data)?;
    Ok(Some(data))
}

pub(super) fn write(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    write!(out, "Content-Length: {}\r\n\r\n", data.len())?;
    out.write_all(data)?;
    out.flush()
}

fn error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}

fn initialize() -> Value {
    json!({"capabilities":{
        "positionEncoding":"utf-16",
        "textDocumentSync":{"openClose":true,"change":2,"save":{"includeText":false}},
        "completionProvider":{"triggerCharacters":[".","#"]},
        "hoverProvider":true,"definitionProvider":true,"referencesProvider":true,
        "documentFormattingProvider":true, "documentSymbolProvider":true,
        "workspaceSymbolProvider":true,"renameProvider":{"prepareProvider":true}
    },"serverInfo":{"name":"rscue","version":env!("CARGO_PKG_VERSION")}})
}

#[derive(Default)]
struct Session {
    ws: Workspace,
    initialized: bool,
    shutdown: bool,
    status: Option<i32>,
}

impl Session {
    fn handle(&mut self, request: &Value) -> Vec<Value> {
        let id = &request["id"];
        let Some(method) = request["method"]
            .as_str()
            .filter(|_| request["jsonrpc"] == "2.0")
        else {
            if request.get("result").is_some() || request.get("error").is_some() {
                return vec![];
            }
            return vec![error(&Value::Null, -32600, "invalid request")];
        };
        let p = &request["params"];
        if request.get("id").is_none() {
            if method == "exit" {
                self.status = Some(i32::from(!self.shutdown));
                return vec![];
            }
            if !self.initialized || self.shutdown {
                return vec![];
            }
            return self.notify(method, p);
        }
        if self.shutdown {
            return vec![error(id, -32600, "server has shut down")];
        }
        let result = match method {
            "initialize" if !self.initialized => {
                self.ws.initialize(p);
                self.initialized = true;
                initialize()
            }
            "initialize" => return vec![error(id, -32600, "server already initialized")],
            _ if !self.initialized => return vec![error(id, -32002, "server not initialized")],
            "shutdown" => {
                self.shutdown = true;
                Value::Null
            }
            method if navigation::METHODS.contains(&method) => {
                match navigation::request(&self.ws, method, p) {
                    Ok(result) => result,
                    Err(msg) => return vec![error(id, -32602, msg)],
                }
            }
            _ => return vec![error(id, -32601, "method not found")],
        };
        vec![json!({"jsonrpc":"2.0","id":id,"result":result})]
    }

    fn notify(&mut self, method: &str, p: &Value) -> Vec<Value> {
        let doc = &p["textDocument"];
        let Some(uri) = doc["uri"].as_str() else {
            return vec![];
        };
        let mut result = vec![];
        match method {
            "textDocument/didOpen" => {
                let (Some(version), Some(text)) = (doc["version"].as_i64(), doc["text"].as_str())
                else {
                    return vec![];
                };
                self.ws.open(uri, Document::new(version, text.to_owned()));
            }
            _ if !self.ws.is_open(uri) => return vec![],
            "textDocument/didChange" => {
                let (Some(version), Ok(changes), Some(old)) = (
                    doc["version"].as_i64(),
                    serde_json::from_value(p["contentChanges"].clone()),
                    self.ws.docs.get_mut(uri),
                ) else {
                    return vec![];
                };
                if !old.change(version, changes) {
                    return vec![];
                }
            }
            "textDocument/didSave" => self.ws.read_siblings(uri),
            "textDocument/didClose" => {
                self.ws.close(uri);
                result.push(json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"uri":uri,"diagnostics":[]}}));
            }
            _ => return vec![],
        }
        result.extend(self.ws.publish(uri));
        result
    }
}

pub(super) fn serve(mut input: impl BufRead, mut out: impl Write) -> io::Result<i32> {
    let mut session = Session::default();
    while let Some(data) = read(&mut input)? {
        let responses = match serde_json::from_slice::<Value>(&data) {
            Ok(value) => session.handle(&value),
            Err(_) => vec![error(&Value::Null, -32700, "parse error")],
        };
        for msg in responses {
            write(&mut out, &serde_json::to_vec(&msg)?)?;
        }
        if let Some(status) = session.status {
            return Ok(status);
        }
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_lengths_do_not_allocate_or_confuse_the_next_message() {
        for data in [
            "Content-Length: 1073741824\r\n\r\n",
            "Content-Length: 2\r\nContent-Length: 9\r\n\r\n{}",
            "Content-Length: -3\r\n\r\n",
            "Other: 9\r\n\r\n",
            "Content-Length: 8\r\n\r\n{}",
        ] {
            assert!(read(&mut data.as_bytes()).is_err());
        }
        let header = format!("X: {}\r\n\r\n", "0".repeat(HEADER_LIMIT));
        assert!(read(&mut header.as_bytes()).is_err());
    }

    #[test]
    fn malformed_json_does_not_end_the_stream() {
        let mut bytes = vec![];
        write(&mut bytes, b"{").unwrap();
        write(
            &mut bytes,
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#,
        )
        .unwrap();
        write(&mut bytes, br#"{"jsonrpc":"2.0","method":"exit"}"#).unwrap();
        let mut responses = vec![];
        assert_eq!(serve(&bytes[..], &mut responses).unwrap(), 1);
        let mut stream = &responses[..];
        let next =
            |b: &mut &[u8]| serde_json::from_slice::<Value>(&read(b).unwrap().unwrap()).unwrap();
        assert_eq!(next(&mut stream)["error"]["code"], -32700);
        assert_eq!(next(&mut stream)["id"], 1);
        assert!(stream.is_empty());
    }
}
