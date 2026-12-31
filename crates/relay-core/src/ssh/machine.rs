//! [`Machine`] over SFTP and SSH exec channels.

use super::connect::Conn;
use super::*;
use crate::machine::*;
use crate::path::sh_quote;
use russh::ChannelMsg;
use russh_sftp::client::error::Error as SftpError;
use russh_sftp::client::fs::Metadata;
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::sync::{mpsc, watch};

pub struct SshMachine {
    id: MachineId,
    conn: RwLock<Option<Arc<Conn>>>,
    pub state: watch::Sender<ConnState>,
}

fn to_stat(m: &Metadata) -> Stat {
    let kind = if m.is_dir() { Kind::Dir } else if m.is_regular() || m.permissions.is_none() { Kind::File } else { Kind::Other };
    Stat { kind, size: m.size.unwrap_or(0), mtime: m.mtime.unwrap_or(0) as u64, mode: m.permissions.map(|p| p & 0o7777), uid: m.uid, gid: m.gid }
}

fn attrs(mode: Option<u32>) -> FileAttributes {
    let mut a = FileAttributes::empty();
    a.permissions = mode.map(|m| m & 0o7777);
    a
}

/// Counts what arrives over SFTP. The library collects listings before it hands
/// them over, so this is the only place where an endless one can be noticed.
pub(super) struct Metered<S> { pub inner: S, pub seen: Arc<AtomicU64> }

impl<S: AsyncRead + Unpin> AsyncRead for Metered<S> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.inner).poll_read(cx, buf);
        self.seen.fetch_add((buf.filled().len() - before) as u64, Ordering::Relaxed);
        r
    }
}
impl<S: AsyncWrite + Unpin> AsyncWrite for Metered<S> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, b: &[u8]) -> Poll<std::io::Result<usize>> { Pin::new(&mut self.inner).poll_write(cx, b) }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> { Pin::new(&mut self.inner).poll_flush(cx) }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> { Pin::new(&mut self.inner).poll_shutdown(cx) }
}

/// A file being read, whose bytes were asked for and so do not count as a listing.
struct Asked { file: russh_sftp::client::fs::File, seen: Arc<AtomicU64> }
impl AsyncRead for Asked {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.file).poll_read(cx, buf);
        self.seen.fetch_sub((buf.filled().len() - before) as u64, Ordering::Relaxed);
        r
    }
}

/// The most a listing may take, in bytes: more than half a million files.
const MAX_LISTING: u64 = 96 << 20;

impl SshMachine {
    pub fn new(id: MachineId) -> Self {
        Self { id, conn: RwLock::new(None), state: watch::channel(ConnState::Offline { error: None }).0 }
    }

    pub fn conn(&self) -> FsResult<Arc<Conn>> {
        let c = self.conn.read().unwrap().clone();
        c.filter(|c| !c.is_closed()).ok_or(FsError::Disconnected)
    }

    pub(super) fn set_conn(&self, c: Option<Arc<Conn>>) {
        *self.conn.write().unwrap() = c;
    }

    /// Runs an SFTP operation, turning any loss of contact into `Disconnected`.
    async fn op<T>(&self, c: &Conn, f: impl Future<Output = Result<T, SftpError>>) -> FsResult<T> {
        let r = tokio::select! {
            r = f => r,
            _ = c.wait_closed() => return Err(FsError::Disconnected),
        };
        r.map_err(|e| self.map(c, e))
    }

    fn map(&self, c: &Conn, e: SftpError) -> FsError {
        match e {
            SftpError::Status(s) => match s.status_code {
                StatusCode::NoSuchFile => FsError::NotFound,
                StatusCode::PermissionDenied => FsError::PermissionDenied,
                StatusCode::NoConnection | StatusCode::ConnectionLost => FsError::Disconnected,
                // The server's own words, which may say anything.
                _ => FsError::Other(super::quoted(&s.error_message, 200)),
            },
            // A server that stops answering is as good as gone. Dropping the
            // connection lets the supervisor establish a working one.
            SftpError::Timeout => {
                c.abandon();
                FsError::Disconnected
            }
            _ if c.is_closed() => FsError::Disconnected,
            SftpError::IO(m) if m.contains("closed") || m.contains("pipe") => {
                c.abandon();
                FsError::Disconnected
            }
            e => FsError::other(e),
        }
    }

    /// The entries of a folder, without names that would lead out of it.
    async fn entries(&self, c: &Conn, path: &str) -> FsResult<Vec<russh_sftp::client::fs::DirEntry>> {
        let start = c.seen.load(Ordering::Relaxed);
        let watch = async {
            loop {
                tokio::time::sleep(Duration::from_millis(100)).await;
                // Signed, as files being read may be counted down first.
                if c.seen.load(Ordering::Relaxed).wrapping_sub(start) as i64 > MAX_LISTING as i64 { return; }
            }
        };
        let dir = tokio::select! {
            r = self.op(c, c.sftp.read_dir(path)) => r?,
            // Only without this connection does the library stop collecting.
            _ = watch => { c.abandon(); return Err(FsError::Other("the server lists more files than Relay can show".into())); }
        };
        Ok(dir.filter(|e| {
            let n = e.file_name();
            let ok = crate::path::is_component(&n);
            if !ok && n != "." && n != ".." { log::warn!("{}: ignored a file name that is a path", self.id); }
            ok
        }).collect())
    }

    async fn write_to(&self, c: &Conn, path: &str, flags: OpenFlags, mode: Option<u32>, data: &[u8]) -> FsResult<()> {
        let f = self.op(c, c.sftp.open_with_flags_and_attributes(path, flags, attrs(mode))).await;
        let mut f = match f {
            // SFTP v3 has no "already exists" status.
            Err(FsError::Other(_)) if flags.contains(OpenFlags::EXCLUDE) && self.op(c, c.sftp.symlink_metadata(path)).await.is_ok() => {
                return Err(FsError::Exists);
            }
            r => r?,
        };
        self.op(c, async {
            f.write_all(data).await?;
            f.flush().await?;
            f.sync_all().await?;
            f.close().await?;
            Ok(())
        })
        .await?;
        if let Some(m) = mode {
            // The server's umask may have cleared bits.
            self.op(c, c.sftp.set_metadata(path, attrs(Some(m)))).await?;
        }
        Ok(())
    }

    /// Opens an interactive terminal channel.
    pub async fn open_shell(&self, cols: u32, rows: u32, dir: Option<&str>, tmux: Option<&str>) -> FsResult<russh::Channel<russh::client::Msg>> {
        let c = self.conn()?;
        let f = async {
            let ch = c.handle.channel_open_session().await?;
            ch.request_pty(false, "xterm-256color", cols, rows, 0, 0, &[]).await?;
            let _ = ch.set_env(false, "COLORTERM", "truecolor").await;
            if dir.is_none() && tmux.is_none() {
                ch.request_shell(true).await?;
            } else {
                let mut s = String::new();
                if let Some(d) = dir {
                    s.push_str(&format!("cd {} 2>/dev/null; ", sh_quote(d)));
                }
                if let Some(t) = tmux {
                    s.push_str(&format!(
                        "if command -v tmux >/dev/null 2>&1; then exec tmux -u new-session -A -s {}; \
                         else echo 'tmux is not installed on this server; using a plain shell.'; fi; ",
                        sh_quote(t)
                    ));
                }
                s.push_str("exec \"${SHELL:-/bin/sh}\" -l");
                ch.exec(true, format!("exec sh -c {}", sh_quote(&s))).await?;
            }
            Ok::<_, russh::Error>(ch)
        };
        tokio::time::timeout(Duration::from_secs(15), f).await.map_err(|_| FsError::Disconnected)?.map_err(FsError::other)
    }

    /// Round-trip time of the live connection.
    pub async fn ping(&self) -> FsResult<Duration> {
        let c = self.conn()?;
        let t = std::time::Instant::now();
        tokio::time::timeout(Duration::from_secs(10), c.handle.send_ping()).await.map_err(|_| FsError::Disconnected)?.map_err(FsError::other)?;
        Ok(t.elapsed())
    }
}

#[async_trait]
impl Machine for SshMachine {
    fn id(&self) -> &MachineId { &self.id }

    async fn stat(&self, path: &str) -> FsResult<Stat> {
        let c = self.conn()?;
        self.op(&c, c.sftp.metadata(path)).await.map(|m| to_stat(&m))
    }

    async fn list(&self, path: &str) -> FsResult<Vec<Entry>> {
        let c = self.conn()?;
        let mut out: Vec<Entry> = self.entries(&c, path).await?.into_iter()
            .map(|e| {
                let m = e.metadata();
                Entry { name: e.file_name(), kind: to_stat(&m).kind, symlink: m.is_symlink(), size: m.size.unwrap_or(0) }
            })
            .collect();
        // Links are resolved together so that latency is paid only once.
        let links = out.iter_mut().filter(|e| e.symlink).map(|e| {
            let c = &c;
            async move {
                let r = self.op(c, c.sftp.metadata(crate::path::join(path, &e.name))).await;
                (e.kind, e.size) = r.map_or((Kind::Other, 0), |m| (to_stat(&m).kind, m.size.unwrap_or(0)));
            }
        });
        futures::future::join_all(links).await;
        sort_entries(&mut out);
        Ok(out)
    }

    async fn read(&self, path: &str, limit: u64) -> FsResult<Vec<u8>> {
        let c = self.conn()?;
        self.op(&c, async {
            let mut f = Asked { file: c.sftp.open(path).await?, seen: c.seen.clone() }.take(limit.saturating_add(1));
            let mut v = Vec::new();
            f.read_to_end(&mut v).await?;
            Ok(v)
        }).await.and_then(|v| if v.len() as u64 > limit { Err(FsError::TooLarge(v.len() as u64)) } else { Ok(v) })
    }

    async fn canonicalize(&self, path: &str) -> FsResult<String> {
        let c = self.conn()?;
        self.op(&c, c.sftp.canonicalize(path)).await
    }

    async fn home(&self) -> FsResult<String> {
        Ok(self.conn()?.home.clone())
    }

    async fn create_new(&self, path: &str, data: &[u8], mode: Option<u32>) -> FsResult<()> {
        let c = self.conn()?;
        self.write_to(&c, path, OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE, mode, data).await
    }

    async fn write_in_place(&self, path: &str, data: &[u8]) -> FsResult<()> {
        let c = self.conn()?;
        self.write_to(&c, path, OpenFlags::WRITE | OpenFlags::TRUNCATE, None, data).await
    }

    async fn rename(&self, from: &str, to: &str) -> FsResult<()> {
        let c = self.conn()?;
        if self.op(&c, c.sftp.symlink_metadata(to)).await.is_ok() {
            return Err(FsError::Exists);
        }
        self.op(&c, c.sftp.rename(from, to)).await
    }

    async fn replace(&self, from: &str, to: &str) -> FsResult<bool> {
        let c = self.conn()?;
        self.op(&c, c.sftp.posix_rename(from, to)).await
    }

    async fn mkdir(&self, path: &str) -> FsResult<()> {
        let c = self.conn()?;
        match self.op(&c, c.sftp.create_dir(path)).await {
            Err(FsError::Other(_)) if self.op(&c, c.sftp.symlink_metadata(path)).await.is_ok() => Err(FsError::Exists),
            r => r,
        }
    }

    async fn remove_file(&self, path: &str) -> FsResult<()> {
        let c = self.conn()?;
        self.op(&c, c.sftp.remove_file(path)).await
    }

    async fn remove_dir(&self, path: &str) -> FsResult<()> {
        let c = self.conn()?;
        self.op(&c, c.sftp.remove_dir(path)).await
    }

    async fn settle(&self, path: &str) -> FsResult<()> {
        let c = self.conn()?;
        match self.op(&c, c.sftp.open_with_flags(path, OpenFlags::WRITE)).await {
            Ok(f) => self.op(&c, async { f.sync_all().await }).await,
            Err(FsError::Disconnected) => Err(FsError::Disconnected),
            // A read-only file cannot be opened for this. The server writes it out in time.
            Err(_) => Ok(()),
        }
    }

    async fn remove_tree(&self, path: &str) -> FsResult<()> {
        if !path.starts_with('/') || crate::path::normalize(path) == "/" {
            return Err(FsError::Other("refusing to delete this path".into()));
        }
        let c = self.conn()?;
        if !self.op(&c, c.sftp.symlink_metadata(path)).await?.is_dir() {
            return self.remove_file(path).await;
        }
        // Collected first, so directories can be removed in reverse order.
        let (mut dirs, mut next) = (vec![path.to_owned()], 0);
        while next < dirs.len() {
            let dir = dirs[next].clone();
            next += 1;
            for e in self.entries(&c, &dir).await? {
                let p = crate::path::join(&dir, &e.file_name());
                if e.metadata().is_dir() { dirs.push(p) } else { self.op(&c, c.sftp.remove_file(p)).await? }
            }
        }
        for d in dirs.into_iter().rev() {
            self.op(&c, c.sftp.remove_dir(d)).await?;
        }
        Ok(())
    }

    async fn open_read(&self, path: &str) -> FsResult<Reader> {
        let c = self.conn()?;
        Ok(Box::new(Asked { file: self.op(&c, c.sftp.open(path)).await?, seen: c.seen.clone() }))
    }

    async fn open_write_new(&self, path: &str, mode: Option<u32>) -> FsResult<Writer> {
        let c = self.conn()?;
        if self.op(&c, c.sftp.symlink_metadata(path)).await.is_ok() {
            return Err(FsError::Exists);
        }
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE;
        Ok(Box::new(self.op(&c, c.sftp.open_with_flags_and_attributes(path, flags, attrs(mode))).await?))
    }

    async fn exec(&self, job: &Job) -> FsResult<ExecOutput> {
        let c = self.conn()?;
        let run = async {
            let mut ch = c.handle.channel_open_session().await.map_err(FsError::other)?;
            ch.exec(true, format!("exec sh -c {}", sh_quote(&job.to_sh()))).await.map_err(FsError::other)?;
            let _ = ch.eof().await;
            let mut out = ExecOutput::default();
            while let Some(m) = ch.wait().await {
                if out.stdout.len().max(out.stderr.len()) > job.limit {
                    let _ = ch.close().await;
                    return Err(FsError::Other(format!("a command wrote more than {} MB and was stopped", job.limit >> 20)));
                }
                match m {
                    ChannelMsg::Data { data } => out.stdout.extend_from_slice(&data),
                    ChannelMsg::ExtendedData { data, .. } => out.stderr.extend_from_slice(&data),
                    ChannelMsg::ExitStatus { exit_status } => out.code = Some(exit_status as i32),
                    ChannelMsg::Failure => return Err(FsError::Other("the server refused to run a command".into())),
                    _ => {}
                }
            }
            Ok(out)
        };
        tokio::select! {
            r = run => r,
            _ = c.wait_closed() => Err(FsError::Disconnected),
            _ = tokio::time::sleep(job.time) => Err(FsError::Other(format!("a command did not finish within {} s", job.time.as_secs()))),
        }
    }

    async fn spawn(&self, job: &Job, out: mpsc::Sender<ProcEvent>, mut cancel: watch::Receiver<bool>) -> FsResult<()> {
        let c = self.conn()?;
        // SSH has no portable way to signal a process group, so the script
        // reports how to reach it: "<group or -> <pid>" on its first line.
        let inner = format!(
            "exec 2>&1; g=$(ps -o pgid= -p $$ 2>/dev/null | tr -d ' '); \
             if [ \"$g\" != \"$$\" ] && [ \"$g\" != \"$PPID\" ]; then g=-; fi; echo \"$g $$\"; {}", job.to_sh()
        );
        let cmd = format!(
            "if command -v setsid >/dev/null 2>&1; then exec setsid -w sh -c {q} 2>/dev/null; else exec sh -c {q}; fi",
            q = sh_quote(&inner)
        );
        let mut ch = c.handle.channel_open_session().await.map_err(FsError::other)?;
        ch.exec(true, format!("exec sh -c {}", sh_quote(&cmd))).await.map_err(FsError::other)?;
        let _ = ch.eof().await;
        let (mut header, mut target) = (Vec::new(), None::<String>);
        let (mut code, mut cancelled) = (None, false);
        loop {
            let m = tokio::select! {
                m = ch.wait() => m,
                _ = c.wait_closed() => return Err(FsError::Disconnected),
                _ = cancelled_by(&mut cancel), if !cancelled && target.is_some() => {
                    cancelled = true;
                    let t = target.clone().unwrap();
                    if t.is_empty() { let _ = ch.close().await; continue; }
                    let _ = tokio::time::timeout(Duration::from_secs(10), self.exec(&Job::script(ending(&t)))).await;
                    continue;
                }
            };
            match m {
                None => break,
                Some(ChannelMsg::ExitStatus { exit_status }) => code = Some(exit_status as i32),
                Some(ChannelMsg::Failure) => return Err(FsError::Other("the server refused to run a command".into())),
                Some(ChannelMsg::Data { data } | ChannelMsg::ExtendedData { data, .. }) => {
                    let mut data = data.to_vec();
                    if target.is_none() {
                        header.extend_from_slice(&data);
                        let Some(i) = header.iter().position(|b| *b == b'\n') else {
                            if header.len() > 4096 { return Err(FsError::Other("the server did not run the command as asked".into())); }
                            continue;
                        };
                        let line = String::from_utf8_lossy(&header[..i]).into_owned();
                        let mut w = line.split_whitespace();
                        let numeric = |s: Option<&str>| s.filter(|s| s.parse::<u32>().is_ok_and(|n| n > 1)).map(str::to_owned);
                        let (g, p) = (numeric(w.next()), numeric(w.next()));
                        target = Some(match (g, p) { (Some(g), _) => format!("-{g}"), (_, Some(p)) => p, _ => String::new() });
                        data = header.split_off(i + 1);
                    }
                    if !data.is_empty() && out.send(ProcEvent::Output(data)).await.is_err() { break; }
                }
                _ => {}
            }
        }
        let _ = out.send(ProcEvent::Exit(code)).await;
        Ok(())
    }
}

/// Reads everything; used by tests of streamed transfers.
#[allow(dead_code)]
pub(crate) async fn drain(mut r: Reader) -> std::io::Result<Vec<u8>> {
    let mut v = Vec::new();
    r.read_to_end(&mut v).await?;
    Ok(v)
}

/// Ends a process, or a group of them with a minus in front: politely first,
/// forcefully if it is still there. Not every shell knows `--` after a signal;
/// dash, the one of Debian and Ubuntu, does not.
fn ending(target: &str) -> String {
    format!("kill -TERM {target} 2>/dev/null; for i in 1 2 3 4; do kill -0 {target} 2>/dev/null || exit 0; sleep 0.5 2>/dev/null || sleep 1; done; kill -KILL {target} 2>/dev/null")
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    use std::process::{Command, Stdio};

    #[test]
    fn every_shell_can_end_a_group() {
        for shell in [&["/bin/sh"][..], &["dash"], &["bash"], &["busybox", "sh"], &["zsh"], &["ksh"]] {
            let run = |script: &str| Command::new(shell[0]).args(&shell[1..]).args(["-c", script]).status();
            if !run(":").is_ok_and(|s| s.success()) { continue; }
            for (ignore, signal) in [("", 15), ("trap '' TERM; ", 9)] {
                let mut c = Command::new("/bin/sh").args(["-c", &format!("{ignore}echo go; sleep 30; :")]).stdout(Stdio::piped()).process_group(0).spawn().unwrap();
                let mut out = BufReader::new(c.stdout.take().unwrap());
                out.read_line(&mut String::new()).unwrap();
                let (t, group) = (std::time::Instant::now(), format!("-{}", c.id()));
                // Collected at once, or it would seem to be there still.
                let end = std::thread::spawn(move || c.wait().unwrap());
                run(&super::ending(&group)).unwrap();
                assert_eq!(end.join().unwrap().signal(), Some(signal), "{shell:?}");
                assert!(t.elapsed().as_secs() < 10);
            }
        }
    }
}
