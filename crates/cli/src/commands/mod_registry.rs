//! Local, ephemeral registry for publishing and consuming modules in tests.

use std::io::{Cursor, Read};
use std::net::TcpListener;
use std::sync::Arc;

use rscue_loader::memory_registry::{MemoryRegistry, Request};
use tiny_http::{Header, Server, StatusCode};

use super::mod_common::plain;
use crate::args::ModRegistryArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext};

pub struct ModRegistryCommand(pub ModRegistryArgs);

impl CliCommand for ModRegistryCommand {
    fn name(&self) -> &'static str {
        "mod registry"
    }

    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let addr = self.0.address.as_deref().unwrap_or("127.0.0.1:0");
        // Prefer IPv4 for localhost, matching Go and the default registry resolver.
        let normalized = addr
            .strip_prefix("localhost:")
            .map(|port| format!("127.0.0.1:{port}"))
            .or_else(|| addr.strip_prefix(':').map(|port| format!("0.0.0.0:{port}")));
        let listener = TcpListener::bind(normalized.as_deref().unwrap_or(addr)).map_err(plain)?;
        let server = Arc::new(Server::from_listener(listener, None).map_err(plain)?);
        let shutdown = Arc::downgrade(&server);
        ctrlc::try_set_handler(move || {
            if let Some(server) = shutdown.upgrade() {
                server.unblock();
            }
        })
        .map_err(plain)?;
        ctx.stdout
            .write_str(&format!("listening on {}\n", server.server_addr()))?;
        ctx.stdout.flush()?;
        let mut registry = MemoryRegistry::default();
        for req in server.incoming_requests() {
            serve(req, &mut registry, ctx)?;
        }
        Ok(0)
    }
}

fn serve(
    mut req: tiny_http::Request,
    registry: &mut MemoryRegistry,
    ctx: &mut CliContext<'_>,
) -> Result<(), CliError> {
    let mut body = Vec::new();
    if req
        .body_length()
        .is_some_and(|size| size as u64 > MemoryRegistry::MAX_BLOB_SIZE)
    {
        let _ = req.respond(tiny_http::Response::empty(413));
        return Ok(());
    }
    if req
        .as_reader()
        .take(MemoryRegistry::MAX_BLOB_SIZE + 1)
        .read_to_end(&mut body)
        .is_err()
    {
        let _ = req.respond(tiny_http::Response::empty(400));
        return Ok(());
    }
    if body.len() as u64 > MemoryRegistry::MAX_BLOB_SIZE {
        let _ = req.respond(tiny_http::Response::empty(413));
        return Ok(());
    }
    let header = |name: &'static str| {
        req.headers()
            .iter()
            .find(|h| h.field.equiv(name))
            .map_or("", |h| h.value.as_str())
    };
    let result = registry.handle(Request {
        method: req.method().as_str(),
        target: req.url(),
        content_type: header("Content-Type"),
        content_range: header("Content-Range"),
        body,
    });
    let status = result.status[..3]
        .parse::<u16>()
        .expect("fixed HTTP status");
    if status == 201
        && let Some((repo, tag)) = req
            .url()
            .split('?')
            .next()
            .and_then(|p| p.strip_prefix("/v2/"))
            .and_then(|p| p.rsplit_once("/manifests/"))
    {
        ctx.stdout.write_str(&format!("tagged {repo}@{tag}\n"))?;
        ctx.stdout.flush()?;
    }
    let headers = result
        .headers
        .into_iter()
        .filter_map(|(key, value)| Header::from_bytes(key, value).ok())
        .collect();
    let size = result.body.len();
    let response = tiny_http::Response::new(
        StatusCode(status),
        headers,
        Cursor::new(result.body),
        Some(size),
        None,
    );
    // A disconnected client must not terminate the registry.
    let _ = req.respond(response);
    Ok(())
}
