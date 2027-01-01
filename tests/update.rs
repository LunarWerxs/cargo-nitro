//! `cargo nitro update` against a local stand-in for GitHub, with a build keeping the old
//! program busy.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const NITRO: &str = env!("CARGO_BIN_EXE_cargo-nitro");

/// Ends the background starter also when an assertion fails; the test would hang otherwise.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

fn exe(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

fn version(program: &Path) -> Option<String> {
    let out = Command::new(program).arg("--version").output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Serves `<root>/<last path part>`, and the redirect to the newest release.
fn serve(root: PathBuf) -> String {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", server.local_addr().unwrap());
    let own = base.clone();
    std::thread::spawn(move || {
        for conn in server.incoming() {
            let mut conn = conn.unwrap();
            let mut buf = [0u8; 4096];
            let n = conn.read(&mut buf).unwrap();
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            let path = request.split(' ').nth(1).unwrap();
            let (head, body) = if path.ends_with("/latest") {
                let to = format!("{own}/releases/tag/v99.0.0");
                (format!("302 Found\r\nLocation: {to}"), Vec::new())
            } else {
                let file = root.join(path.rsplit('/').next().unwrap());
                ("200 OK".to_string(), fs::read(file).unwrap())
            };
            let head = format!(
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            conn.write_all(head.as_bytes()).unwrap();
            conn.write_all(&body).unwrap();
        }
    });
    base
}

#[test]
fn update_waits_for_running_builds_and_never_leaves_a_gap() {
    let (target, ext) = if cfg!(windows) {
        ("x86_64-pc-windows-msvc", "zip")
    } else {
        ("x86_64-unknown-linux-gnu", "tar.gz")
    };
    let root = std::env::temp_dir().join(format!("cargo-nitro-update-{}", std::process::id()));
    let package = format!("cargo-nitro-v99.0.0-{target}");
    let bin = root.join("bin");
    fs::create_dir_all(root.join(&package)).unwrap();
    fs::create_dir_all(&bin).unwrap();
    let live = bin.join(exe("cargo-nitro"));
    fs::copy(NITRO, &live).unwrap();

    fs::write(
        root.join("new.rs"),
        "fn main() { println!(\"cargo-nitro 99.0.0\"); }",
    )
    .unwrap();
    let ok = |cmd: &mut Command| assert!(cmd.status().unwrap().success());
    ok(Command::new("rustc")
        .current_dir(&root)
        .args(["new.rs", "-o"])
        .arg(root.join(&package).join(exe("cargo-nitro"))));
    let archive = format!("{package}.{ext}");
    let tar = if cfg!(windows) {
        PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32/tar.exe")
    } else {
        "tar".into()
    };
    ok(Command::new(tar)
        .current_dir(&root)
        .args(["-a", "-cf", &archive, &package]));

    let url = serve(root.clone());
    let update = || {
        Command::new(&live)
            .arg("update")
            .env("CARGO_NITRO_TEST_REPO_URL", &url)
            .output()
            .unwrap()
    };

    // A wrong checksum changes nothing.
    fs::write(
        root.join("SHA256SUMS.txt"),
        format!("{}  {archive}\n", "0".repeat(64)),
    )
    .unwrap();
    let out = update();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("does not match its checksum"));
    let old = version(&live).unwrap();
    assert_ne!(old, "cargo-nitro 99.0.0");

    let sum = if cfg!(windows) {
        let out = Command::new("certutil")
            .args(["-hashfile", &archive, "SHA256"])
            .current_dir(&root)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        text.lines().nth(1).unwrap().trim().replace(' ', "")
    } else {
        let out = Command::new("sha256sum")
            .arg(root.join(&archive))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)[..64].to_string()
    };
    fs::write(root.join("SHA256SUMS.txt"), format!("{sum}  {archive}\n")).unwrap();

    // A "build": the old program runs for eight seconds as the wrapper of a slow compiler.
    fs::write(
        root.join("slow.rs"),
        "fn main() { std::thread::sleep(std::time::Duration::from_secs(8)); }",
    )
    .unwrap();
    let slow = root.join(exe("rustc"));
    ok(Command::new("rustc")
        .current_dir(&root)
        .args(["slow.rs", "-o"])
        .arg(&slow));
    let mut build = Command::new(&live)
        .arg(&slow)
        .arg("-vV")
        .stdout(Stdio::null())
        .spawn()
        .unwrap();

    let (stop, failed) = (AtomicBool::new(false), AtomicBool::new(false));
    std::thread::scope(|s| {
        // Other builds keep starting the program all the while.
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                if version(&live).is_none() {
                    failed.store(true, Ordering::Relaxed);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let _stop = StopOnDrop(&stop);
        let out = update();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success(), "{out:?}");
        if cfg!(windows) {
            assert!(said.contains("as soon as no build is running"), "{said}");
            assert_eq!(version(&live).unwrap(), old, "still busy");
        }
        let deadline = Instant::now() + Duration::from_secs(30);
        while version(&live).as_deref() != Some("cargo-nitro 99.0.0") {
            assert!(Instant::now() < deadline, "the update never took over");
            std::thread::sleep(Duration::from_millis(50));
        }
    });
    assert!(build.wait().unwrap().success());
    assert!(!failed.load(Ordering::Relaxed), "the program was missing");
    assert_eq!(
        version(&bin.join(exe("cargo-nitro.previous"))).unwrap(),
        old
    );
    std::thread::sleep(Duration::from_millis(500));
    let _ = fs::remove_dir_all(&root);
}
