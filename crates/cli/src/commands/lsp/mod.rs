//! Native Language Server Protocol implementation for CUE buffers.
mod daemon;
mod document;
mod navigation;
mod rpc;
mod workspace;

use std::io::{self, Write};

use super::mod_common::plain;
use crate::args::LspArgs;
use crate::error::CliError;
use crate::traits::{CliCommand, CliContext, OutputSink};

pub struct LspCommand(pub LspArgs);

impl CliCommand for LspCommand {
    fn name(&self) -> &'static str {
        "lsp"
    }
    fn execute(&self, ctx: &mut CliContext<'_>) -> Result<i32, CliError> {
        let args = &self.0;
        match args.subcommands.as_slice() {
            [] => {}
            [serve] if serve == "serve" => {}
            [serve, arg, ..] if serve == "serve" => {
                return Err(plain(format!(
                    "unknown command {arg:?} for \"cue lsp serve\""
                )));
            }
            [arg, ..] => return Err(plain(format!("unknown command {arg:?} for \"cue lsp\""))),
        }
        if let Some(addr) = &args.listen {
            return daemon::listen(ctx, addr, args.listen_timeout.as_deref());
        }
        if let Some(addr) = &args.remote {
            return daemon::forward(ctx, addr, &args.remote_listen_timeout);
        }
        rpc::serve(io::stdin().lock(), Sink(ctx.stdout)).map_err(plain)
    }
}

struct Sink<'a>(&'a mut dyn OutputSink);
impl Write for Sink<'_> {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .write_bytes(data)
            .map_err(|e| io::Error::other(e.to_string()))?;
        Ok(data.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(|e| io::Error::other(e.to_string()))
    }
}
