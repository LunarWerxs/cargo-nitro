//! Sources that change while rustc runs must never poison the cache.
//!
//! Every scenario builds a crate whose const evaluation signals "I am compiling" through its
//! own timing, changes an input during that compile, and then rebuilds in a brand-new target
//! directory: the program must always print what the files on disk say.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WRAPPER: &str = env!("CARGO_BIN_EXE_cargo-nitro");

struct Project {
    root: PathBuf,
    /// Empty = plain cargo without any cache (the control).
    wrapper: &'static str,
}

impl Project {
    fn new(name: &str, wrapper: &'static str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "cargo-nitro-edit-{name}-{}-{nanos}",
            std::process::id()
        ));
        let p = Project { root, wrapper };
        fs::create_dir_all(p.src().join("part")).unwrap();
        fs::write(
            p.root.join("demo/Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
        )
        .unwrap();
        // rustc reads every module up front, then spends seconds on `SLOW`.
        fs::write(
            p.src().join("main.rs"),
            "#![allow(long_running_const_eval)]\n\
             #[path = \"part/value.rs\"] mod value;\n\
             const SLOW: u64 = { let mut i = 0u64; let mut x = 1u64;\n\
               while i < 2_500_000 { x = x.wrapping_mul(31).wrapping_add(i); i += 1; } x };\n\
             fn main() { assert!(SLOW != 1); println!(\"{}\", value::VALUE); }\n",
        )
        .unwrap();
        fs::write(p.value(), source(1)).unwrap();
        p
    }

    fn src(&self) -> PathBuf {
        self.root.join("demo/src")
    }

    fn value(&self) -> PathBuf {
        self.src().join("part/value.rs")
    }

    fn stats(&self) -> String {
        fs::read_to_string(self.root.join("stats.log")).unwrap_or_default()
    }

    fn start(&self, target: &str) -> Child {
        Command::new("cargo")
            .current_dir(self.root.join("demo"))
            .args(["build", "--quiet"])
            .env("CARGO_TARGET_DIR", self.root.join(target))
            .env("RUSTC_WRAPPER", self.wrapper)
            // `build_with_edit` watches the incremental directory; CI turns it off by default.
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_NITRO_CAS_DIR", self.root.join("cas"))
            .env("CARGO_NITRO_STATS_FILE", self.root.join("stats.log"))
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    fn build_and_run(&self, target: &str) -> String {
        assert!(self.start(target).wait().unwrap().success());
        self.run(target)
    }

    fn run(&self, target: &str) -> String {
        let exe = format!("demo{}", std::env::consts::EXE_SUFFIX);
        let out = Command::new(self.root.join(target).join("debug").join(exe))
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Start a build, apply `edit` while rustc is busy, and return what the finished program
    /// prints. Panics when the edit missed the compile, so a scenario can never pass vacuously.
    fn build_with_edit(&self, target: &str, edit: impl Fn()) -> String {
        let mut child = self.start(target);
        let deadline = Instant::now() + Duration::from_secs(60);
        // The incremental session directory appears once rustc is past reading its arguments;
        // the modules are parsed within milliseconds after that.
        let session = self.root.join(target).join("debug/incremental");
        while fs::read_dir(&session).map_or(0, |d| d.count()) == 0 {
            assert!(Instant::now() < deadline, "rustc never started");
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(700));
        edit();
        assert!(
            child.try_wait().unwrap().is_none(),
            "compile ended before the edit"
        );
        assert!(child.wait().unwrap().success());
        self.run(target)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn source(v: u32) -> String {
    format!("pub const VALUE: u32 = {v};\n")
}

fn restore_mtime(path: &Path, to: SystemTime) {
    fs::OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(to)
        .unwrap();
}

/// An edit during the compile: the running compile still yields the old value, and every later
/// build must yield the new one.
fn plain_edit(wrapper: &'static str) {
    let p = Project::new("plain", wrapper);
    let first = p.build_with_edit("t1", || fs::write(p.value(), source(2)).unwrap());
    assert_eq!(first, "1", "the edit must land after rustc read the source");
    assert_eq!(p.build_and_run("t1"), "2", "same target dir");
    assert_eq!(p.build_and_run("t2"), "2", "new target dir");
}

#[test]
fn edit_during_compile_is_never_served_later() {
    plain_edit(WRAPPER);
}

#[test]
fn control_plain_cargo_without_the_cache() {
    plain_edit("");
}

#[test]
fn edit_with_restored_mtime_is_never_served_later() {
    let p = Project::new("mtime", WRAPPER);
    let old = fs::metadata(p.value()).unwrap().modified().unwrap();
    // Same length, same mtime: only the change time (or the content) tells them apart.
    let first = p.build_with_edit("t1", || {
        fs::write(p.value(), source(2)).unwrap();
        restore_mtime(&p.value(), old);
    });
    assert_eq!(first, "1");
    assert_eq!(p.build_and_run("t2"), "2");
}

#[test]
fn directory_swapped_during_compile_is_never_served_later() {
    let p = Project::new("swap", WRAPPER);
    // The replacement was written long before the compile, so its file times all look old.
    fs::create_dir_all(p.src().join("other")).unwrap();
    fs::write(p.src().join("other/value.rs"), source(2)).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    let first = p.build_with_edit("t1", || {
        fs::rename(p.src().join("part"), p.src().join("gone")).unwrap();
        fs::rename(p.src().join("other"), p.src().join("part")).unwrap();
    });
    assert_eq!(first, "1");
    assert_eq!(p.build_and_run("t2"), "2");
}

#[test]
fn source_deleted_during_compile_stays_a_dependency() {
    let p = Project::new("deleted", WRAPPER);
    let first = p.build_with_edit("t1", || fs::remove_file(p.value()).unwrap());
    assert_eq!(first, "1");
    fs::write(p.value(), source(2)).unwrap();
    assert_eq!(p.build_and_run("t2"), "2");
}

#[test]
fn undisturbed_compile_is_still_cached() {
    let p = Project::new("calm", WRAPPER);
    assert_eq!(p.build_and_run("t1"), "1");
    assert_eq!(p.build_and_run("t2"), "1");
    assert_eq!(p.stats().replace("\r\n", "\n"), "MISS demo\nHIT demo\n");
}

/// The C/C++ cache keys on a preprocessor pass and then lets the compiler read the source again.
/// A fake compiler makes the edit land exactly between the two.
#[test]
fn c_source_edited_between_preprocessor_and_compiler() {
    const FAKE_GCC: &str = r##"
        use std::{env, fs, path::Path, thread::sleep, time::Duration};
        fn main() {
            let args: Vec<String> = env::args().skip(1).collect();
            let src = args.iter().find(|a| a.ends_with(".c")).unwrap();
            if args.iter().any(|a| a == "-E") {
                println!("# 1 \"{}\"\n{}", src.replace('\\', "\\\\"), fs::read_to_string(src).unwrap());
                return;
            }
            fs::write("started", "").unwrap();
            while !Path::new("go").exists() { sleep(Duration::from_millis(5)); }
            let out = &args[args.iter().position(|a| a == "-o").unwrap() + 1];
            fs::copy(src, out).unwrap();
        }"##;
    let p = Project::new("cc", WRAPPER);
    let gcc = p.root.join(format!("gcc{}", std::env::consts::EXE_SUFFIX));
    fs::write(p.root.join("fake.rs"), FAKE_GCC).unwrap();
    let built = Command::new("rustc")
        .current_dir(&p.root)
        .args(["--edition=2024", "fake.rs", "-o"])
        .arg(&gcc)
        .status()
        .unwrap();
    assert!(built.success());
    fs::write(p.root.join("a.c"), "int old;").unwrap();
    std::thread::sleep(Duration::from_millis(200));

    let compile = |out: &str| {
        Command::new(WRAPPER)
            .current_dir(&p.root)
            .arg("--cc-wrapper")
            .arg(&gcc)
            .args(["-c", "a.c", "-o", out])
            .env("CARGO_NITRO_CAS_DIR", p.root.join("cas"))
            .env("CARGO_NITRO_STATS_FILE", p.root.join("stats.log"))
            .env_remove("OUT_DIR")
            .spawn()
            .unwrap()
    };
    let object = |out: &str| fs::read_to_string(p.root.join(out)).unwrap();

    let mut first = compile("1.o");
    let deadline = Instant::now() + Duration::from_secs(20);
    while !p.root.join("started").exists() {
        assert!(Instant::now() < deadline, "the compiler never started");
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::write(p.root.join("a.c"), "int new;").unwrap();
    fs::write(p.root.join("go"), "").unwrap();
    assert!(first.wait().unwrap().success());
    assert_eq!(object("1.o"), "int new;", "the edit must land in between");

    // The old text is what the key described: it must not fetch the new object.
    fs::write(p.root.join("a.c"), "int old;").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    assert!(compile("2.o").wait().unwrap().success());
    assert_eq!(object("2.o"), "int old;");
    // And an undisturbed compile is still cached.
    assert!(compile("3.o").wait().unwrap().success());
    assert_eq!(object("3.o"), "int old;");
    assert!(
        p.stats().trim_end().ends_with("CC-HIT a.c"),
        "{}",
        p.stats()
    );
}
