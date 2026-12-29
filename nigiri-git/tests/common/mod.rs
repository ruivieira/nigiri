#![allow(dead_code)]

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

use nigiri_git::AccessPolicy;

pub struct TestPolicy {
    pub allow_hosts: bool,
    pub external: bool,
    pub resolved: Result<Vec<SocketAddr>, String>,
}

impl Default for TestPolicy {
    fn default() -> Self {
        Self {
            allow_hosts: true,
            external: true,
            resolved: Ok(vec!["127.0.0.1:0".parse().unwrap()]),
        }
    }
}

impl AccessPolicy for TestPolicy {
    fn allows_host(&self, _host: &str, _port: u16) -> bool {
        self.allow_hosts
    }
    fn allows_external_processes(&self) -> bool {
        self.external
    }
    fn resolve(&self, _host: &str, _port: u16) -> Result<Vec<SocketAddr>, String> {
        self.resolved.clone()
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned()
}

pub fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn git_file(dir: &Path, rel: &str, contents: &str) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

pub fn init_repo(dir: &Path, sha256: bool) {
    std::fs::create_dir_all(dir).unwrap();
    if sha256 {
        git(dir, &["init", "-b", "main", "--object-format=sha256"]);
    } else {
        git(dir, &["init", "-b", "main"]);
    }
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git_file(dir, "a.txt", "one\n");
    git(dir, &["add", "a.txt"]);
    git(dir, &["commit", "-m", "first"]);
}

pub fn commit_file(dir: &Path, rel: &str, contents: &str, message: &str) -> String {
    git_file(dir, rel, contents);
    git(dir, &["add", rel]);
    git(dir, &["commit", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

pub fn read_file(dir: &Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap()
}

pub fn tmpdir() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

pub fn repo_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
