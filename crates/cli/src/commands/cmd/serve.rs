//! HTTP services reuse the compiled workflow, with separate CUE data and
//! completion state for every request. Only the matching route and its
//! upstream tasks are evaluated with the request's inputs.
use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use percent_encoding::percent_decode_str;
use rscue_core::{MaterializedList, MaterializedStruct, ValueKind};
use tiny_http::{Header, Request, Response, Server};

use super::{Input, Path, Task, Value, Workflow, bytes, fields, lookup, plain, string, strings};
use crate::{error::CliError, traits::CliContext};

type HandlerResult = Result<Response<Cursor<Vec<u8>>>, CliError>;
type Values = BTreeMap<String, Vec<Value>>;

struct Route {
    task: Path,
    method: Option<String>,
    pattern: String,
    text: bool,
}

pub(super) fn listen(
    ctx: &mut CliContext<'_>,
    workflow: &Workflow<'_>,
    tasks: &[Task<'_>],
) -> Result<(), CliError> {
    let mut groups = BTreeMap::<&str, Vec<Route>>::new();
    for task in tasks.iter().filter(|t| t.kind == "tool/http.Serve") {
        let input = Input(task.value);
        let address = input.text("listenAddr").map_err(plain)?;
        let routing = Input(input.get("routing").map_err(plain)?);
        let pattern = routing.text("path").map_err(plain)?.to_owned();
        let method = routing
            .optional("method")
            .map_err(plain)?
            .map(string)
            .transpose()
            .map_err(plain)?
            .map(str::to_owned);
        let text = Input(input.get("request").map_err(plain)?)
            .get("body")
            .map_err(plain)?
            .kind()
            == ValueKind::String;
        let routes = groups.entry(address).or_default();
        if routes
            .iter()
            .any(|r| r.method == method && r.pattern == pattern)
        {
            return Err(plain(format!("duplicate HTTP route {pattern:?}")));
        }
        routes.push(Route {
            task: task.path.clone(),
            method,
            pattern,
            text,
        });
    }
    let mut servers = Vec::new();
    for (address, mut routes) in groups {
        let address = address
            .strip_prefix("localhost:")
            .map(|port| format!("127.0.0.1:{port}"))
            .or_else(|| {
                address
                    .strip_prefix(':')
                    .map(|port| format!("0.0.0.0:{port}"))
            })
            .unwrap_or_else(|| address.to_owned());
        let listener = TcpListener::bind(address).map_err(plain)?;
        let server = Server::from_listener(listener, None).map_err(plain)?;
        routes.sort_by_cached_key(|r| {
            std::cmp::Reverse((
                r.pattern.split('/').filter(|s| !s.starts_with('{')).count(),
                !r.pattern.contains("...}"),
                r.pattern.len(),
                r.method.is_some(),
            ))
        });
        ctx.stderr
            .write_str(&format!("listening on {}\n", server.server_addr()))?;
        servers.push((server, routes));
    }
    ctx.stderr.flush()?;
    let stopped = Arc::new(AtomicBool::new(false));
    let shutdown = stopped.clone();
    ctrlc::try_set_handler(move || shutdown.store(true, Ordering::Release)).map_err(plain)?;
    while !stopped.load(Ordering::Acquire) {
        for (server, routes) in &servers {
            let Some(mut request) = server.recv_timeout(Duration::from_millis(25))? else {
                continue;
            };
            let response = handle(ctx, workflow, routes, &mut request).unwrap_or_else(|e| {
                Response::from_string(format!("error handling request: {e}\n"))
                    .with_status_code(500)
            });
            // A disconnected client must not terminate the service.
            let _ = request.respond(response);
        }
    }
    Ok(())
}

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

fn captures(pattern: &str, path: &str) -> Option<MaterializedStruct> {
    let mut values = MaterializedStruct::new();
    if pattern == "/" {
        return Some(values);
    }
    let mut segments = path.split('/');
    let mut parts = pattern.split('/').peekable();
    while let Some(part) = parts.next() {
        let actual = segments.next()?;
        if part.is_empty() && parts.peek().is_none() {
            return Some(values);
        }
        if let Some(name) = part.strip_prefix('{').and_then(|s| s.strip_suffix('}')) {
            if let Some(name) = name.strip_suffix("...") {
                let tail = std::iter::once(actual)
                    .chain(segments)
                    .collect::<Vec<_>>()
                    .join("/");
                return Some(values.with_field(name, Value::string(decode(&tail))));
            }
            if name == "$" {
                if !actual.is_empty() {
                    return None;
                }
            } else if actual.is_empty() {
                return None;
            } else {
                values = values.with_field(name, Value::string(decode(actual)));
            }
        } else if decode(part) != decode(actual) {
            return None;
        }
    }
    segments.next().is_none().then_some(values)
}

fn parse_form(values: &mut Values, text: &str) {
    for item in text.split('&').filter(|s| !s.is_empty()) {
        let (name, value) = item.split_once('=').unwrap_or((item, ""));
        let decode = |s: &str| decode(&s.replace('+', " "));
        values
            .entry(decode(name))
            .or_default()
            .push(Value::string(decode(value)));
    }
}

fn object(values: Values) -> Value {
    Value::Struct(
        values
            .into_iter()
            .fold(MaterializedStruct::new(), |st, (name, list)| {
                st.with_field(name, Value::List(MaterializedList::closed(list)))
            }),
    )
}

fn handle(
    ctx: &mut CliContext<'_>,
    workflow: &Workflow<'_>,
    routes: &[Route],
    req: &mut Request,
) -> HandlerResult {
    let method = req.method().as_str().to_owned();
    let url = req.url().to_owned();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    let mut status = 404;
    let Some((route, values)) = routes.iter().find_map(|route| {
        let values = captures(&route.pattern, path)?;
        if let Some(m) = &route.method
            && m != &method
            && !(m == "GET" && method == "HEAD")
        {
            status = 405;
            return None;
        }
        Some((route, values))
    }) else {
        return Ok(Response::from_data(vec![]).with_status_code(status));
    };
    let mut headers = Values::new();
    let mut form = Values::new();
    let mut parse_body = false;
    for h in req.headers() {
        if h.field.equiv("Content-Type")
            && h.value.as_str().split(';').next() == Some("application/x-www-form-urlencoded")
        {
            parse_body = true;
        }
        headers
            .entry(h.field.to_string())
            .or_default()
            .push(Value::string(h.value.as_str()));
    }
    const LIMIT: u64 = 64 * 1024 * 1024;
    let mut body = Vec::new();
    req.as_reader().take(LIMIT + 1).read_to_end(&mut body)?;
    if body.len() as u64 > LIMIT {
        return Ok(Response::from_data(vec![]).with_status_code(413));
    }
    if parse_body {
        parse_form(&mut form, &String::from_utf8_lossy(&body));
    }
    parse_form(&mut form, query);
    let body = if route.text {
        Value::string(String::from_utf8(body).map_err(plain)?)
    } else {
        Value::bytes(body)
    };
    let request = MaterializedStruct::new()
        .with_field("method", Value::string(method))
        .with_field("url", Value::string(url))
        .with_field("pathValues", Value::Struct(values))
        .with_field("header", object(headers))
        .with_field("trailer", object(Values::new()))
        .with_field("form", object(form))
        .with_field("body", body);
    let result = workflow.run(ctx, &route.task, Some(Value::Struct(request)))?;
    let task = lookup(&result, &route.task).ok_or_else(|| plain("no handler for request"))?;
    let response = Input(Input(task).get("response").map_err(plain)?);
    let status = match response.optional("statusCode").map_err(plain)? {
        Some(v) => v
            .as_int()
            .and_then(|n| n.to_i64())
            .filter(|code| (100..=999).contains(code))
            .ok_or_else(|| plain("invalid response.statusCode"))? as u16,
        None => 200,
    };
    let data = response
        .optional("body")
        .map_err(plain)?
        .map(bytes)
        .transpose()
        .map_err(plain)?
        .unwrap_or_default();
    let mut output = Response::from_data(data).with_status_code(status);
    if let Some(header) = response.optional("header").map_err(plain)? {
        for (name, value) in fields(header) {
            let vals = if value.kind() == ValueKind::List {
                strings(value).map_err(plain)?
            } else {
                vec![string(value).map_err(plain)?]
            };
            for val in vals {
                if val.contains(['\n', '\r']) || name.contains(['\n', '\r', ':']) {
                    return Err(plain("invalid HTTP header"));
                }
                output.add_header(
                    Header::from_bytes(name.as_str(), val)
                        .map_err(|_| plain("invalid HTTP header"))?,
                );
            }
        }
    }
    Ok(output)
}
