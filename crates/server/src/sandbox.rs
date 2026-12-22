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
//!   directories (programs, libraries, fonts, a few files of `/etc`) are
//!   visible, plus the paths named with `--read` and `--write`. The data
//!   directory, the configuration and the TLS key are never among them,
//!   wherever they are ([`keep_out`]). Nor can the tool send signals to
//!   other processes (Linux 6.12 and later).
//! - No sockets (seccomp): not to the network, and not to the database
//!   either, which lets the server's user in without a password.
//! - Of the server's environment only what a tool goes by.
//! - Resource limits: CPU time, memory, the size of files written, no core
//!   dumps. When memory runs out all the same, the tool ends first and not
//!   the server.
//! - No new privileges (set-uid programs gain nothing).
//!
//! On a kernel without Landlock, and on other systems, the tool runs as it
//! did before; a tool must never fail because it could not be boxed in.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

/// The sub-command of this program that boxes a tool in.
pub const LAUNCHER: &str = "run-tool";

static OWN: OnceLock<Vec<PathBuf>> = OnceLock::new();

/// The server's own files (data, configuration, TLS key), which no tool sees
/// even when they are kept in one of the system's directories.
pub fn keep_out(paths: Vec<PathBuf>) {
    let _ = OWN.set(paths);
}

/// A command for `tool` that may read `read` and write below `write`
/// (directories, or single files) besides the system's own files. Add the
/// tool's arguments to it as to any command.
pub fn command(tool: &str, read: &[&Path], write: &[&Path]) -> Command {
    let Some(me) = launcher() else { return Command::new(tool) };
    let mut c = Command::new(me);
    named(&mut c);
    c.arg(LAUNCHER);
    for p in read {
        c.arg("--read").arg(p);
    }
    for p in write {
        c.arg("--write").arg(p);
    }
    for p in OWN.get().into_iter().flatten() {
        c.arg("--hide").arg(p);
    }
    c.arg("--").arg(tool);
    c
}

/// This program, when it can box tools in.
fn launcher() -> Option<PathBuf> {
    if !cfg!(target_os = "linux") || cfg!(test) {
        // Under `cargo test` the running program is the test binary.
        return None;
    }
    // Not by its name: after an update there is another program of that name,
    // or none, until the server is restarted.
    Some(PathBuf::from("/proc/self/exe")).filter(|p| p.exists())
}

/// This program started again for a job on an uploaded file (see
/// `officejob`), without the environment. `None` where it can't be.
pub fn own(sub_command: &str) -> Option<Command> {
    let mut c = Command::new(launcher()?);
    named(&mut c);
    c.arg(sub_command).env_clear();
    Some(c)
}

/// Shown in the process list instead of `/proc/self/exe`.
fn named(c: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::arg0(c, "ondura-server");
    #[cfg(not(unix))]
    let _ = c;
}

/// Confines this process to what it has been handed: no file at all, no
/// sockets, a minute of processor time and two gigabytes of memory.
pub fn shut_in() {
    #[cfg(target_os = "linux")]
    {
        use landlock::{ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, Scope};
        limits(60, 2 << 30);
        // Best effort, as in `confine`.
        let _ = Ruleset::default()
            .handle_access(AccessFs::from_all(ABI::V5))
            .and_then(|r| r.handle_access(AccessNet::from_all(ABI::V5)))
            .and_then(|r| r.scope(Scope::from_all(ABI::V6)))
            .and_then(|r| r.create())
            .and_then(|r| r.restrict_self());
        refuse_sockets();
    }
}

/// Processor time in seconds, memory in bytes, no core dumps; and when the
/// machine runs out of memory, this process ends first.
#[cfg(target_os = "linux")]
fn limits(seconds: u64, memory: u64) {
    use rlimit::Resource;
    let _ = Resource::CORE.set(0, 0);
    let _ = Resource::CPU.set(seconds, seconds);
    let _ = Resource::DATA.set(memory, memory);
    let _ = std::fs::write("/proc/self/oom_score_adj", "1000");
}

/// `run-tool [--read PATH]… [--write PATH]… [--hide PATH]… -- TOOL ARGS…`:
/// confine this process and become the tool. Returns only when the tool
/// can't be started.
pub fn launch(args: &[std::ffi::OsString]) -> anyhow::Error {
    let (mut read, mut write, mut hide) = (Vec::<PathBuf>::new(), Vec::<PathBuf>::new(), Vec::<PathBuf>::new());
    let mut i = 0;
    while i < args.len() {
        match args[i].to_str() {
            Some("--read") if i + 1 < args.len() => read.push((&args[i + 1]).into()),
            Some("--write") if i + 1 < args.len() => write.push((&args[i + 1]).into()),
            Some("--hide") if i + 1 < args.len() => hide.push((&args[i + 1]).into()),
            Some("--") => break,
            _ => return anyhow::anyhow!("run-tool: unexpected argument"),
        }
        i += 2;
    }
    let Some(tool) = args.get(i + 1) else { return anyhow::anyhow!("run-tool: no tool named") };
    confine(&read, &write, &hide);
    let mut c = Command::new(tool);
    c.args(&args[i + 2..]).env_clear().envs(std::env::vars_os().filter(|(k, _)| passed_on(&k.to_string_lossy())));
    // Temporary files go where the tool may write.
    if let Some(dir) = write.iter().find(|p| p.is_dir()) {
        c.env("TMPDIR", dir);
    }
    exec(c)
}

/// Environment variables a tool may go by. Not the others: an administrator
/// can have handed the server a password in one.
fn passed_on(name: &str) -> bool {
    matches!(name, "PATH" | "HOME" | "LANG" | "TZ" | "LD_LIBRARY_PATH" | "TESSDATA_PREFIX" | "OMP_THREAD_LIMIT" | "LIBHEIF_PLUGIN_PATH")
        || name.starts_with("LC_")
        || name.starts_with("FONTCONFIG_")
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
fn confine(read: &[PathBuf], write: &[PathBuf], hide: &[PathBuf]) {
    limits(600, 4 << 30);
    let _ = rlimit::Resource::FSIZE.set(2 << 30, 2 << 30);
    // Best effort by design: whatever the kernel doesn't know is left out.
    let _ = landlock_rules(read, write, hide);
    refuse_sockets();
}

#[cfg(not(target_os = "linux"))]
fn confine(_read: &[PathBuf], _write: &[PathBuf], _hide: &[PathBuf]) {}

/// Programs, libraries and fonts of the system; missing ones are skipped.
#[cfg(target_os = "linux")]
const SYSTEM: [&str; 12] = ["/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/opt", "/nix", "/snap", "/proc", "/sys/devices/system/cpu", "/var/cache/fontconfig"];

/// What programs look up in `/etc` as they start. Only this: the server's
/// configuration and TLS key are usually there too.
#[cfg(target_os = "linux")]
const SETTINGS: [&str; 18] = [
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/ld.so.preload",
    "/etc/ld-musl-x86_64.path",
    "/etc/ld-musl-aarch64.path",
    "/etc/alternatives",
    "/etc/fonts",
    "/etc/localtime",
    "/etc/timezone",
    "/etc/locale.alias",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/ssl/openssl.cnf",
    "/etc/pki/tls/openssl.cnf",
    "/etc/crypto-policies",
    "/etc/gnutls",
];

/// `roots` without what `hidden` names: a directory that has something
/// hidden in it is taken apart into its entries.
#[cfg(target_os = "linux")]
fn without(roots: &[&str], hidden: &[PathBuf]) -> Vec<PathBuf> {
    let hidden: Vec<PathBuf> = hidden.iter().filter_map(|h| h.canonicalize().ok()).collect();
    let mut open: Vec<PathBuf> = roots.iter().map(PathBuf::from).collect();
    let mut out = Vec::new();
    while let Some(p) = open.pop() {
        let Ok(real) = p.canonicalize() else { continue };
        if hidden.iter().any(|h| real.starts_with(h)) {
            continue;
        }
        if hidden.iter().any(|h| h.starts_with(&real)) {
            open.extend(std::fs::read_dir(&real).into_iter().flatten().flatten().map(|e| e.path()));
        } else {
            out.push(p);
        }
    }
    out
}

/// Refuses sockets, and what reaches into other processes, to this process
/// and the tool it becomes.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn refuse_sockets() {
    use libc::{BPF_ABS, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W};
    const NATIVE: u32 = if cfg!(target_arch = "x86_64") { 0xc000_003e } else { 0xc000_00b7 };
    // io_uring makes sockets without the call named so.
    let calls = [libc::SYS_socket, libc::SYS_io_uring_setup, libc::SYS_ptrace, libc::SYS_process_vm_readv, libc::SYS_process_vm_writev, libc::SYS_pidfd_getfd];
    let n = calls.len() as u8;
    let step = |code: u32, k: u32, yes: u8, no: u8| libc::sock_filter { code: code as u16, jt: yes, jf: no, k };
    let load = |at: usize| step(BPF_LD | BPF_W | BPF_ABS, at as u32, 0, 0);
    let mut filter = vec![
        load(std::mem::offset_of!(libc::seccomp_data, arch)),
        // Calls of another architecture have other numbers: none of them.
        step(BPF_JMP | BPF_JEQ | BPF_K, NATIVE, 0, n + 3),
        load(std::mem::offset_of!(libc::seccomp_data, nr)),
        step(BPF_JMP | BPF_JGE | BPF_K, 0x4000_0000, n + 1, 0),
    ];
    filter.extend(calls.iter().zip((1..=n).rev()).map(|(call, to_refused)| step(BPF_JMP | BPF_JEQ | BPF_K, *call as u32, to_refused, 0)));
    filter.push(step(BPF_RET | BPF_K, libc::SECCOMP_RET_ALLOW, 0, 0));
    filter.push(step(BPF_RET | BPF_K, libc::SECCOMP_RET_ERRNO | libc::EACCES as u32, 0, 0));
    let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_mut_ptr() };
    // SAFETY: `program` points to `filter`, which lives until after the
    // calls, and the kernel copies it. Both calls only limit this process.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 {
            libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &program as *const libc::sock_fprog);
        }
    }
}

#[cfg(all(target_os = "linux", not(any(target_arch = "x86_64", target_arch = "aarch64"))))]
fn refuse_sockets() {}

#[cfg(target_os = "linux")]
fn landlock_rules(read: &[PathBuf], write: &[PathBuf], hide: &[PathBuf]) -> Result<(), landlock::RulesetError> {
    use landlock::{ABI, Access, AccessFs, AccessNet, Ruleset, RulesetAttr, RulesetCreatedAttr, Scope, path_beneath_rules};
    let abi = ABI::V5;
    const DEVICES: [&str; 4] = ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"];
    Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .handle_access(AccessNet::from_all(abi))?
        .scope(Scope::from_all(ABI::V6))?
        .create()?
        .add_rules(path_beneath_rules(without(&SYSTEM, hide), AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(without(&SETTINGS, hide), AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(DEVICES, AccessFs::from_read(abi) | AccessFs::WriteFile))?
        .add_rules(path_beneath_rules(read, AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(write, AccessFs::from_all(abi)))?
        .restrict_self()?;
    Ok(())
}
