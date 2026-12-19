//! External tools on files people upload run boxed in.
//!
//! Previews, OCR and text extraction hand uploaded files to `ffmpeg`,
//! `pdftoppm`, `pdftotext`, `tesseract` and `heif-convert`. Those are large
//! C programs reading hostile input, so a hole in one of them must not reach
//! the mail store, the configuration or the network.
//!
//! [`command`] therefore doesn't start the tool itself: it starts this
//! program again as `ondura-server run-tool … -- <tool> <args>`. That
//! process ([`launch`]) confines itself and then becomes the tool:
//!
//! - Landlock: the file system is read-only and only the system's own
//!   directories (programs, libraries, fonts, `/etc`) are visible, plus the
//!   paths named with `--read` and `--write`. The data directory and the
//!   configuration are not among them. TCP connections are refused where
//!   the kernel can (Linux 6.7 and later).
//! - Resource limits: CPU time, the size of files written, no core dumps.
//! - No new privileges (set-uid programs gain nothing).
//!
//! On a kernel without Landlock, and on other systems, the tool runs as it
//! did before; a tool must never fail because it could not be boxed in.

use std::path::Path;
use std::process::Command;

/// The sub-command of this program that boxes a tool in.
pub const LAUNCHER: &str = "run-tool";

/// A command for `tool` that may read `read` and write below `write`
/// (directories, or single files) besides the system's own files. Add the
/// tool's arguments to it as to any command.
pub fn command(tool: &str, read: &[&Path], write: &[&Path]) -> Command {
    let Some(me) = launcher() else { return Command::new(tool) };
    let mut c = Command::new(me);
    c.arg(LAUNCHER);
    for p in read {
        c.arg("--read").arg(p);
    }
    for p in write {
        c.arg("--write").arg(p);
    }
    c.arg("--").arg(tool);
    c
}

/// This program, when it can box tools in.
fn launcher() -> Option<std::path::PathBuf> {
    if !cfg!(target_os = "linux") || cfg!(test) {
        // Under `cargo test` the running program is the test binary.
        return None;
    }
    std::env::current_exe().ok().filter(|p| p.is_file())
}

/// `run-tool [--read PATH]… [--write PATH]… -- TOOL ARGS…`: confine this
/// process and become the tool. Returns only when the tool can't be started.
pub fn launch(args: &[std::ffi::OsString]) -> anyhow::Error {
    let mut read: Vec<std::path::PathBuf> = Vec::new();
    let mut write: Vec<std::path::PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--read") if i + 1 < args.len() => read.push((&args[i + 1]).into()),
            Some("--write") if i + 1 < args.len() => write.push((&args[i + 1]).into()),
            Some("--") => break,
            _ => return anyhow::anyhow!("run-tool: unexpected argument"),
        }
        i += 2;
    }
    let Some(tool) = args.get(i + 1) else { return anyhow::anyhow!("run-tool: no tool named") };
    confine(&read, &write);
    let mut c = Command::new(tool);
    c.args(&args[i + 2..]);
    // Temporary files go where the tool may write.
    if let Some(dir) = write.iter().find(|p| p.is_dir()) {
        c.env("TMPDIR", dir);
    }
    exec(c)
}

#[cfg(unix)]
fn exec(mut c: Command) -> anyhow::Error {
    use std::os::unix::process::CommandExt;
    anyhow::Error::new(c.exec()).context("run-tool: start the tool")
}

#[cfg(not(unix))]
fn exec(mut c: Command) -> anyhow::Error {
    match c.status() {
        Ok(s) => std::process::exit(s.code().unwrap_or(1)),
        Err(e) => anyhow::Error::new(e).context("run-tool: start the tool"),
    }
}

#[cfg(target_os = "linux")]
fn confine(read: &[std::path::PathBuf], write: &[std::path::PathBuf]) {
    use rlimit::Resource;
    let _ = Resource::CORE.set(0, 0);
    let _ = Resource::CPU.set(600, 600);
    let _ = Resource::FSIZE.set(2 << 30, 2 << 30);
    // Best effort by design: whatever the kernel doesn't know is left out.
    let _ = landlock_rules(read, write);
}

#[cfg(not(target_os = "linux"))]
fn confine(_read: &[std::path::PathBuf], _write: &[std::path::PathBuf]) {}

#[cfg(target_os = "linux")]
fn landlock_rules(read: &[std::path::PathBuf], write: &[std::path::PathBuf]) -> Result<(), landlock::RulesetError> {
    use landlock::{ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, path_beneath_rules};
    let abi = ABI::V5;
    // Programs, libraries, fonts and settings of the system; missing ones are skipped.
    const SYSTEM: [&str; 13] = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc", "/opt", "/nix", "/snap", "/proc", "/sys/devices/system/cpu", "/var/cache/fontconfig"];
    const DEVICES: [&str; 4] = ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"];
    Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .handle_access(AccessNet::from_all(abi))?
        .create()?
        .add_rules(path_beneath_rules(SYSTEM, AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(DEVICES, AccessFs::from_read(abi) | AccessFs::WriteFile))?
        .add_rules(path_beneath_rules(read, AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(write, AccessFs::from_all(abi)))?
        .restrict_self()?;
    Ok(())
}
