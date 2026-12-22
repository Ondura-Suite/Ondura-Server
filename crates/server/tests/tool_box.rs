//! What a tool started with `ondura-server run-tool` can reach, and what a
//! job on an uploaded file (`ondura-server office-job`) can. The tool here is
//! this test program itself, started again as [`probe`].
#![cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]

use std::io::Write;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};

/// Looks around in the box and prints what it can do.
#[test]
fn probe() {
    let Ok(dir) = std::env::var("LC_ONDURA_PROBE") else { return };
    let dir = Path::new(&dir);
    let can = |what: &str, ok: bool| println!("\n{what}: {ok}");
    can("reads its file", std::fs::read(dir.join("given/in.txt")).is_ok());
    can("writes its file", std::fs::write(dir.join("out/a.txt"), "x").is_ok());
    can("sees time zone and users", std::fs::read("/etc/passwd").is_ok());
    can("reads the data", std::fs::read(dir.join("data/mail.db")).is_ok());
    can("lists the data", std::fs::read_dir(dir.join("data")).is_ok());
    can("reads the settings", std::fs::read("/etc/hosts").is_ok());
    can("writes elsewhere", std::fs::write(dir.join("given/b.txt"), "x").is_ok());
    can("asks the database", UnixStream::connect(dir.join("db.sock")).is_ok());
    can("sends", std::net::UdpSocket::bind("127.0.0.1:0").is_ok());
    can("knows the password", std::env::var_os("PGPASSWORD").is_some());
    let first = std::env::var("LC_ONDURA_PARENT").unwrap();
    can("reads the server's environment", std::fs::read(format!("/proc/{first}/environ")).is_ok_and(|e| !e.is_empty()));
}

/// The kernel's version of Landlock; negative without it.
fn landlock() -> i64 {
    // SAFETY: with no attributes and the flag 1 the call only returns a number.
    unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) }
}

#[test]
fn a_tool_reaches_only_what_it_is_given() {
    let dir = std::env::temp_dir().join(format!("ondura-box-{}", std::process::id()));
    for d in ["given", "out", "data"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
    }
    std::fs::write(dir.join("given/in.txt"), "x").unwrap();
    std::fs::write(dir.join("data/mail.db"), "x").unwrap();
    let _db = UnixListener::bind(dir.join("db.sock")).unwrap();
    let me = std::env::current_exe().unwrap();
    // The data lies in a directory the tool may read, as it does below /opt.
    let out = Command::new(env!("CARGO_BIN_EXE_ondura-server"))
        .arg("run-tool")
        .arg("--read")
        .arg(&me)
        .arg("--read")
        .arg(dir.join("given/in.txt"))
        .arg("--write")
        .arg(dir.join("out"))
        .arg("--hide")
        .arg(dir.join("data"))
        .arg("--")
        .arg(&me)
        .args(["--exact", "probe", "--nocapture", "--test-threads", "1"])
        .env("LC_ONDURA_PROBE", &dir)
        .env("LC_ONDURA_PARENT", std::process::id().to_string())
        .env("PGPASSWORD", "secret")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let _ = std::fs::remove_dir_all(&dir);
    let can = |what: &str| text.lines().find_map(|l| l.strip_prefix(what)?.strip_prefix(": ")).unwrap_or_else(|| panic!("{what}? {text} {}", String::from_utf8_lossy(&out.stderr))) == "true";
    for what in ["reads its file", "writes its file", "sees time zone and users"] {
        assert!(can(what), "{what}");
    }
    for what in ["asks the database", "sends", "knows the password"] {
        assert!(!can(what), "{what}");
    }
    if landlock() > 0 {
        for what in ["reads the data", "lists the data", "reads the settings", "writes elsewhere"] {
            assert!(!can(what), "{what}");
        }
        // Root may read any process's environment, the server's user may not.
        // SAFETY: only returns the user id.
        if unsafe { libc::geteuid() } != 0 {
            assert!(!can("reads the server's environment"));
        }
    }
}

/// The programs the server starts still do their work in there.
#[test]
fn a_pdf_gets_its_picture_and_text() {
    if Command::new("pdftoppm").arg("-v").output().is_err() || Command::new("pdftotext").arg("-v").output().is_err() {
        eprintln!("skipping: pdftoppm and pdftotext aren't installed");
        return;
    }
    let dir = std::env::temp_dir().join(format!("ondura-box-pdf-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("out")).unwrap();
    let page = "BT /F1 24 Tf 72 700 Td (Hallo Vorschau) Tj ET";
    let pdf = format!(
        "%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n\
         3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 595 842]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n\
         4 0 obj<</Length {}>>stream\n{page}\nendstream endobj\n5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\n\
         trailer<</Size 6/Root 1 0 R>>\n%%EOF",
        page.len()
    );
    let file = dir.join("a.pdf");
    std::fs::write(&file, pdf).unwrap();
    let boxed = |write: Option<&Path>| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ondura-server"));
        c.arg("run-tool").arg("--read").arg(&file);
        if let Some(w) = write {
            c.arg("--write").arg(w);
        }
        c.arg("--");
        c
    };
    let drawn = boxed(Some(&dir.join("out"))).args(["pdftoppm", "-png", "-singlefile", "-scale-to", "480"]).arg(&file).arg(dir.join("out/page")).output().unwrap();
    let picture = std::fs::read(dir.join("out/page.png")).unwrap_or_default();
    let text = boxed(None).arg("pdftotext").arg(&file).arg("-").output().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(picture.starts_with(b"\x89PNG"), "{drawn:?}");
    assert!(String::from_utf8_lossy(&text.stdout).contains("Hallo Vorschau"), "{text:?}");
}

/// Shuts itself in as a job does, then looks around.
#[test]
fn shut_in_probe() {
    let Some(file) = std::env::var_os("ONDURA_PROBE_FILE") else { return };
    ondura_server::sandbox::shut_in();
    let can = |what: &str, ok: bool| println!("\n{what}: {ok}");
    can("reads", std::fs::read(&file).is_ok());
    can("lists", std::fs::read_dir("/usr").is_ok());
    can("writes", std::fs::write(Path::new(&file).with_extension("new"), "x").is_ok());
    can("starts programs", Command::new("/bin/true").status().is_ok());
    can("sends", std::net::UdpSocket::bind("127.0.0.1:0").is_ok());
    can("takes three gigabytes", Vec::<u8>::new().try_reserve_exact(3 << 30).is_ok());
    can("still works", vec![1u8; 1 << 20].iter().map(|b| *b as usize).sum::<usize>() == 1 << 20);
}

#[test]
fn a_job_has_only_what_it_was_handed() {
    let file = std::env::temp_dir().join(format!("ondura-job-{}.txt", std::process::id()));
    std::fs::write(&file, "x").unwrap();
    let out = Command::new(std::env::current_exe().unwrap()).args(["--exact", "shut_in_probe", "--nocapture", "--test-threads", "1"]).env("ONDURA_PROBE_FILE", &file).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let written = std::fs::remove_file(file.with_extension("new")).is_ok();
    let _ = std::fs::remove_file(&file);
    let can = |what: &str| text.lines().find_map(|l| l.strip_prefix(what)?.strip_prefix(": ")).unwrap_or_else(|| panic!("{what}? {text}")) == "true";
    assert!(can("still works"));
    assert!(!can("sends") && !can("takes three gigabytes"), "{text}");
    if landlock() > 0 {
        assert!(!can("reads") && !can("lists") && !can("writes") && !can("starts programs") && !written, "{text}");
    }
}

/// A head and files as `officejob` sends them.
fn message(parts: &[&[u8]]) -> Vec<u8> {
    parts.iter().flat_map(|p| [&(p.len() as u64).to_le_bytes()[..], p].concat()).collect()
}

fn job(input: &[u8]) -> std::process::Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_ondura-server")).arg("office-job").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn a_job_answers() {
    let out = job(&message(&[br#"{"open":{"format":"csv","stem":"Liste"}}"#, b"a;b\r\n1;2\r\n"]));
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains(r#"{"done":null}"#) && text.contains("Liste") && text.contains("B2\t2"), "{text}");
    let out = job(&message(&[br#"{"open":{"format":"docx","stem":"Brief"}}"#, b"not a document"]));
    assert!(out.status.success() && String::from_utf8_lossy(&out.stdout).contains(r#"{"refused":{"broken":"#), "{out:?}");
    assert!(!job(b"").status.success());
}
