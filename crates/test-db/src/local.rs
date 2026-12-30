use anyhow::{Context, Result, bail, ensure};
use sqlx::mysql::MySqlConnectOptions;
use std::fs::File;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use tempfile::TempDir;

const SYSTEM_DIRS: [&str; 2] = ["/usr/sbin", "/usr/local/sbin"];

pub struct LocalServer {
    child: Child,
    dir: TempDir,
}

fn find_program(name: &str) -> Result<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(SYSTEM_DIRS.map(PathBuf::from))
        .map(|dir| dir.join(name))
        .find(|file| file.is_file())
        .with_context(|| format!("{name} is not installed"))
}

impl LocalServer {
    pub fn start() -> Result<Self> {
        let server = find_program("mariadbd")?;
        let installer = find_program("mariadb-install-db")?;
        let dir = tempfile::Builder::new().prefix("zst").tempdir()?;
        let data = format!("--datadir={}", dir.path().join("data").display());

        let install = Command::new(installer)
            .args(["--no-defaults", "--skip-test-db"])
            .arg("--auth-root-authentication-method=normal")
            .arg(&data)
            .stdin(Stdio::null())
            .output()?;
        ensure!(
            install.status.success(),
            "mariadb-install-db failed: {}",
            String::from_utf8_lossy(&install.stderr)
        );

        let log = File::create(dir.path().join("log"))?;
        let child = Command::new(server)
            .args(["--no-defaults", "--skip-networking"])
            .arg(&data)
            .arg(format!("--socket={}", dir.path().join("s").display()))
            .arg(format!("--pid-file={}", dir.path().join("pid").display()))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?;
        Ok(Self { child, dir })
    }

    pub fn options(&self) -> MySqlConnectOptions {
        MySqlConnectOptions::new()
            .username("root")
            .socket(self.dir.path().join("s"))
    }

    pub fn check_running(&mut self) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            let log = std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default();
            bail!("mariadbd exited with {status}: {log}");
        }
        Ok(())
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
