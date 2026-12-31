//! A real OpenSSH server run as the current user. SFTP starts in `home`
//! inside its folder. Also used by the tests of the application.
#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Server { child: Option<Child>, pub port: u16, pub dir: PathBuf }

pub fn sshd() -> Option<&'static str> {
    ["/usr/sbin/sshd", "/usr/bin/sshd"].into_iter().find(|p| Path::new(p).exists())
}

impl Server {
    /// `None` when OpenSSH is not installed.
    pub fn new(dir: &Path, name: &str, client_pub: &str) -> Option<Self> {
        sshd()?;
        let dir = dir.join(name);
        std::fs::create_dir_all(dir.join("home")).unwrap();
        std::fs::write(dir.join("auth"), client_pub).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut s = Self { child: None, port, dir };
        s.new_host_key();
        s.start();
        Some(s)
    }
    pub fn new_host_key(&self) {
        let k = self.dir.join("host");
        let _ = std::fs::remove_file(&k);
        let _ = std::fs::remove_file(k.with_extension("pub"));
        assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(&k).status().unwrap().success());
    }
    pub fn start(&mut self) {
        let d = self.dir.display();
        std::fs::write(self.dir.join("cfg"), format!(
            "Port {}\nListenAddress 127.0.0.1\nHostKey {d}/host\nAuthorizedKeysFile {d}/auth\nStrictModes no\nUsePAM no\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\nPidFile none\nSubsystem sftp internal-sftp -d {d}/home\n", self.port)).unwrap();
        let c = Command::new(sshd().unwrap()).args(["-D", "-e", "-f"]).arg(self.dir.join("cfg"))
            .stderr(std::fs::File::create(self.dir.join("log")).unwrap()).stdin(Stdio::null()).spawn().unwrap();
        self.child = Some(c);
        let t = Instant::now();
        while std::net::TcpStream::connect(("127.0.0.1", self.port)).is_err() {
            assert!(t.elapsed() < Duration::from_secs(5), "{}", std::fs::read_to_string(self.dir.join("log")).unwrap());
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    /// Kills the listener and every session process it spawned.
    pub fn stop(&mut self) {
        let Some(mut c) = self.child.take() else { return };
        fn kill(pid: u32) {
            let out = Command::new("pgrep").args(["-P", &pid.to_string()]).output().unwrap();
            for p in String::from_utf8_lossy(&out.stdout).split_whitespace() { kill(p.parse().unwrap()); }
            let _ = Command::new("kill").args(["-9", &pid.to_string()]).stderr(Stdio::null()).status();
        }
        kill(c.id());
        let _ = c.wait();
    }
}
impl Drop for Server { fn drop(&mut self) { self.stop() } }
