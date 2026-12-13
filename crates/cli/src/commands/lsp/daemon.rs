//! A separate workspace and stack per connected editor. An idle timeout
//! only starts after the last editor disconnects.
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};

use super::{CliContext, CliError, Sink, plain, rpc};

trait Connection: Read + Write + Send + Sized + 'static {
    fn clone_stream(&self) -> io::Result<Self>;
    fn close_writer(&self) -> io::Result<()>;
}

macro_rules! connection {
    ($t:ty) => {
        impl Connection for $t {
            fn clone_stream(&self) -> io::Result<Self> {
                self.try_clone()
            }
            fn close_writer(&self) -> io::Result<()> {
                self.shutdown(Shutdown::Write)
            }
        }
    };
}
connection!(TcpStream);
#[cfg(unix)]
connection!(UnixStream);

fn duration(s: &str) -> Result<Duration, CliError> {
    let ns = rscue_stdlib::go_time::parse_go_duration(s).map_err(plain)?;
    u64::try_from(ns)
        .map(Duration::from_nanos)
        .map_err(|_| plain("timeout cannot be negative"))
}

fn tcp(addr: &str) -> String {
    let addr = addr.strip_prefix("tcp;").unwrap_or(addr);
    addr.strip_prefix("localhost:")
        .or_else(|| addr.strip_prefix(':'))
        .map_or_else(|| addr.to_owned(), |port| format!("127.0.0.1:{port}"))
}

pub(super) fn listen(
    ctx: &mut CliContext<'_>,
    address: &str,
    timeout: Option<&str>,
) -> Result<i32, CliError> {
    let idle = timeout.map(duration).transpose()?.filter(|t| !t.is_zero());
    let (network, addr) = address.split_once(';').unwrap_or(("tcp", address));
    let mut report = |bound: &str| -> Result<(), CliError> {
        ctx.stderr.write_str(&format!(
            "cuelsp daemon: listening on {network} network, address {addr} ({bound})\n"
        ))?;
        ctx.stderr.flush()
    };
    match network {
        "tcp" => {
            use std::net::ToSocketAddrs;
            let sock = tcp(addr)
                .to_socket_addrs()?
                .find(|a| a.ip().is_loopback())
                .ok_or_else(|| {
                    plain("LSP listeners require a loopback address or a Unix socket")
                })?;
            let listener = TcpListener::bind(sock)?;
            listener.set_nonblocking(true)?;
            report(&listener.local_addr()?.to_string())?;
            serve(idle, || listener.accept().map(|p| p.0))?;
        }
        #[cfg(unix)]
        "unix" => {
            use std::os::unix::fs::PermissionsExt;
            let listener = UnixListener::bind(addr)?;
            let _cleanup = SocketFile(addr);
            std::fs::set_permissions(addr, std::fs::Permissions::from_mode(0o600))?;
            listener.set_nonblocking(true)?;
            report(addr)?;
            serve(idle, || listener.accept().map(|p| p.0))?;
        }
        _ => return Err(plain(format!("unsupported LSP network {network:?}"))),
    }
    ctx.stderr.write_str("cuelsp daemon: exiting\n")?;
    ctx.stderr.flush()?;
    Ok(0)
}

#[cfg(unix)]
struct SocketFile<'a>(&'a str);

#[cfg(unix)]
impl Drop for SocketFile<'_> {
    fn drop(&mut self) {
        use std::os::unix::fs::FileTypeExt;
        if std::fs::symlink_metadata(self.0).is_ok_and(|m| m.file_type().is_socket()) {
            let _ = std::fs::remove_file(self.0);
        }
    }
}

fn serve<S: Connection>(
    idle: Option<Duration>,
    accept: impl Fn() -> io::Result<S>,
) -> io::Result<()> {
    let (tx, rx) = mpsc::channel();
    let mut active = 0usize;
    let mut since = Instant::now();
    loop {
        match accept() {
            Ok(socket) => {
                let input = socket.clone_stream()?;
                let done = tx.clone();
                thread::Builder::new()
                    .name("rscue-lsp".into())
                    .stack_size(16 * 1024 * 1024)
                    .spawn(move || {
                        let _done = Done(done);
                        let _ = rpc::serve(BufReader::new(input), socket);
                    })?;
                active += 1;
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
        let mut interval = Duration::from_millis(10);
        if active == 0
            && let Some(timeout) = idle
        {
            let left = timeout.saturating_sub(since.elapsed());
            if left.is_zero() {
                return Ok(());
            }
            interval = interval.min(left);
        }
        if rx.recv_timeout(interval).is_ok() {
            active -= 1;
            since = Instant::now();
        }
    }
}

struct Done(mpsc::Sender<()>);
impl Drop for Done {
    fn drop(&mut self) {
        let _ = self.0.send(());
    }
}

pub(super) fn forward(
    ctx: &mut CliContext<'_>,
    address: &str,
    timeout: &str,
) -> Result<i32, CliError> {
    match address.split_once(';').unwrap_or(if address == "auto" {
        ("auto", "")
    } else {
        ("tcp", address)
    }) {
        ("tcp", addr) => relay(ctx, TcpStream::connect(tcp(addr))?),
        #[cfg(unix)]
        ("unix", addr) => relay(ctx, UnixStream::connect(addr)?),
        #[cfg(unix)]
        ("auto", name) => relay(ctx, auto(name, timeout)?),
        (network, _) => Err(plain(format!("unsupported LSP network {network:?}"))),
    }
}

fn relay(ctx: &mut CliContext<'_>, stream: impl Connection) -> Result<i32, CliError> {
    let mut writer = stream.clone_stream()?;
    let upload =
        thread::Builder::new()
            .name("lsp-forward".into())
            .spawn(move || -> io::Result<()> {
                let mut input = io::stdin().lock();
                while let Some(data) = rpc::read(&mut input)? {
                    rpc::write(&mut writer, &data)?;
                    if serde_json::from_slice::<serde_json::Value>(&data)
                        .is_ok_and(|m| m["method"] == "exit")
                    {
                        break;
                    }
                }
                writer.close_writer()
            })?;
    let mut reader = BufReader::new(stream);
    let mut out = Sink(ctx.stdout);
    while let Some(data) = rpc::read(&mut reader)? {
        rpc::write(&mut out, &data)?;
    }
    if upload.is_finished() {
        upload.join().map_err(|_| plain("LSP upload failed"))??;
    }
    Ok(0)
}

#[cfg(unix)]
fn auto(name: &str, timeout: &str) -> Result<UnixStream, CliError> {
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
    use std::process::{Command, Stdio};
    use std::{env, fs, path::PathBuf};

    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(plain("invalid LSP daemon name"));
    }
    duration(timeout)?;
    let root = env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .ok_or_else(|| plain("set HOME or XDG_RUNTIME_DIR for automatic LSP connections"))?;
    let dir = root.join("rscue");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.permissions().mode() & 0o077 != 0 {
        return Err(plain("LSP socket directory is not private"));
    }
    let socket = dir.join(format!("lsp-{name}.sock"));
    let lock = fs::File::create(dir.join(format!("lsp-{name}.lock")))?;
    lock.lock()?;
    match UnixStream::connect(&socket) {
        Ok(stream) => return Ok(stream),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e)
            if e.kind() == io::ErrorKind::ConnectionRefused
                && fs::symlink_metadata(&socket)?.file_type().is_socket() =>
        {
            fs::remove_file(&socket)?
        }
        Err(e) => return Err(e.into()),
    }
    let mut child = Command::new(env::current_exe()?)
        .args(["lsp", "serve", "--listen"])
        .arg(format!("unix;{}", socket.display()))
        .args(["--listen-timeout", timeout])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let start = Instant::now();
    loop {
        if let Ok(stream) = UnixStream::connect(&socket) {
            thread::spawn(move || {
                let _ = child.wait();
            });
            return Ok(stream);
        }
        if let Some(status) = child.try_wait()? {
            return Err(plain(format!("LSP daemon failed: {status}")));
        }
        if start.elapsed() > Duration::from_secs(5) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(plain("timed out starting LSP daemon"));
        }
        thread::sleep(Duration::from_millis(10));
    }
}
