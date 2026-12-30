use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "ferrojet-e2e-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cargo-ferrojet"))
}

#[test]
fn end_to_end_wrapper_clean_target_hit_and_include_str_invalidation() {
    let root = temp_dir("wrapper");
    let cas_dir = root.join("cas");
    let stats_file = root.join("stats.log");
    let proj = root.join("demo");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(proj.join("src").join("asset.txt"), "hello-v1").unwrap();
    fs::write(
        proj.join("src").join("main.rs"),
        "fn main() { println!(\"{}\", include_str!(\"asset.txt\")); }\n",
    )
    .unwrap();

    let wrapper = bin_path();

    let run_cargo = |target_name: &str| {
        let tdir = root.join(target_name);
        let out = std::process::Command::new("cargo")
            .current_dir(&proj)
            .args(["build", "--quiet"])
            .env("CARGO_TARGET_DIR", &tdir)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("FERROJET_CAS_DIR", &cas_dir)
            .env("FERROJET_STATS_FILE", &stats_file)
            .env("FERROJET_LOG", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo build failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bin = tdir
            .join("debug")
            .join(if cfg!(windows) { "demo.exe" } else { "demo" });
        let run_out = std::process::Command::new(bin).output().unwrap();
        assert!(run_out.status.success());
        (
            String::from_utf8_lossy(&run_out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // 1. Cold build populates CAS.
    let (v1, log1) = run_cargo("t1");
    assert_eq!(v1, "hello-v1");
    assert!(
        log1.contains("MISS demo"),
        "expected MISS on cold build, got: {log1}"
    );

    // 2. Clean target directory t2 must HIT CAS and produce identical binary.
    let (v1_hit, log2) = run_cargo("t2");
    assert_eq!(v1_hit, "hello-v1");
    assert!(
        log2.contains("HIT  demo"),
        "expected HIT on clean target t2, got: {log2}"
    );

    // 3. Edit include_str! asset -> MUST MISS and produce updated output.
    fs::write(proj.join("src").join("asset.txt"), "hello-v2").unwrap();
    let (v2, log3) = run_cargo("t3");
    assert_eq!(v2, "hello-v2");
    assert!(
        log3.contains("MISS demo"),
        "expected MISS after include_str! edit, got: {log3}"
    );

    // Verify FERROJET_STATS_FILE recorded exact MISS/HIT/MISS lines.
    let stats_raw = fs::read_to_string(&stats_file)
        .unwrap()
        .replace("\r\n", "\n");
    assert_eq!(
        stats_raw, "MISS demo\nHIT demo\nMISS demo\n",
        "unexpected stats file: {stats_raw:?}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn end_to_end_multi_crate_workspace_build_rs_proc_macro_lib_bin() {
    let root = temp_dir("multicrate");
    let cas_dir = root.join("cas");
    let ws = root.join("ws");

    fs::create_dir_all(ws.join("my_macro").join("src")).unwrap();
    fs::create_dir_all(ws.join("my_lib").join("src")).unwrap();
    fs::create_dir_all(ws.join("my_bin").join("src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"my_macro\", \"my_lib\", \"my_bin\"]\n",
    )
    .unwrap();

    fs::write(
        ws.join("my_macro").join("Cargo.toml"),
        "[package]\nname = \"my_macro\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[lib]\nproc-macro = true\n",
    )
    .unwrap();
    fs::write(
        ws.join("my_macro").join("src").join("lib.rs"),
        "use proc_macro::TokenStream;\n\
         #[proc_macro]\n\
         pub fn tag(_input: TokenStream) -> TokenStream {\n\
             \"\\\"macro-ok\\\"\".parse().unwrap()\n\
         }\n",
    )
    .unwrap();

    fs::write(
        ws.join("my_lib").join("Cargo.toml"),
        "[package]\nname = \"my_lib\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(ws.join("my_lib").join("gen_input.txt"), "gen-v1").unwrap();
    fs::write(
        ws.join("my_lib").join("build.rs"),
        "use std::fs;\n\
         use std::path::PathBuf;\n\
         fn main() {\n\
             println!(\"cargo::rerun-if-changed=gen_input.txt\");\n\
             let val = fs::read_to_string(\"gen_input.txt\").unwrap();\n\
             let out = PathBuf::from(std::env::var(\"OUT_DIR\").unwrap()).join(\"generated.rs\");\n\
             fs::write(out, format!(\"pub const GEN: &str = {val:?};\\n\")).unwrap();\n\
         }\n",
    )
    .unwrap();
    fs::write(
        ws.join("my_lib").join("src").join("lib_asset.txt"),
        "inc-v1",
    )
    .unwrap();
    fs::write(
        ws.join("my_lib").join("src").join("lib.rs"),
        "include!(concat!(env!(\"OUT_DIR\"), \"/generated.rs\"));\n\
         pub const INC: &str = include_str!(\"lib_asset.txt\");\n\
         pub fn summary() -> String { format!(\"{GEN}|{INC}\") }\n",
    )
    .unwrap();

    fs::write(
        ws.join("my_bin").join("Cargo.toml"),
        "[package]\nname = \"my_bin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
         [dependencies]\nmy_lib = { path = \"../my_lib\" }\nmy_macro = { path = \"../my_macro\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("my_bin").join("src").join("main.rs"),
        "fn main() { println!(\"{}|{}\", my_lib::summary(), my_macro::tag!()); }\n",
    )
    .unwrap();

    let wrapper = bin_path();

    let run_ws = |target_name: &str| {
        let tdir = root.join(target_name);
        let out = std::process::Command::new("cargo")
            .current_dir(&ws)
            .args(["build", "--workspace", "--message-format=short"])
            .env("CARGO_TARGET_DIR", &tdir)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("FERROJET_CAS_DIR", &cas_dir)
            .env("FERROJET_LOG", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "workspace build ({target_name}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let bin = tdir.join("debug").join(if cfg!(windows) {
            "my_bin.exe"
        } else {
            "my_bin"
        });
        let run_out = std::process::Command::new(bin).output().unwrap();
        assert!(run_out.status.success());
        (
            String::from_utf8_lossy(&run_out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // (a) Cold build populates CAS with MISS for every crate.
    let (v1, log1) = run_ws("t1");
    assert_eq!(v1, "gen-v1|inc-v1|macro-ok");
    for krate in ["my_macro", "my_lib", "my_bin"] {
        assert!(
            log1.contains(&format!("MISS {krate}")),
            "expected MISS {krate} on cold build:\n{log1}"
        );
    }

    // (b) Brand-new empty target dir t2 must HIT CAS across ALL crates and match output.
    let (v1_hit, log2) = run_ws("t2");
    assert_eq!(v1_hit, "gen-v1|inc-v1|macro-ok");
    for krate in ["my_macro", "my_lib", "my_bin"] {
        assert!(
            log2.contains(&format!("HIT  {krate}")),
            "expected HIT {krate} on clean target t2:\n{log2}"
        );
    }

    // (c1) Edit OUT_DIR-generated input -> my_lib (and my_bin) MUST MISS and update output.
    fs::write(ws.join("my_lib").join("gen_input.txt"), "gen-v2").unwrap();
    let (v2, log3) = run_ws("t3");
    assert_eq!(v2, "gen-v2|inc-v1|macro-ok");
    assert!(
        log3.contains("MISS my_lib"),
        "expected MISS my_lib after OUT_DIR input edit:\n{log3}"
    );
    assert!(
        log3.contains("MISS my_bin"),
        "expected MISS my_bin after my_lib changed:\n{log3}"
    );
    assert!(
        log3.contains("HIT  my_macro"),
        "expected HIT my_macro (untouched):\n{log3}"
    );

    // (c2) Edit include_str! input -> my_lib (and my_bin) MUST MISS and update output.
    fs::write(
        ws.join("my_lib").join("src").join("lib_asset.txt"),
        "inc-v2",
    )
    .unwrap();
    let (v3, log4) = run_ws("t4");
    assert_eq!(v3, "gen-v2|inc-v2|macro-ok");
    assert!(
        log4.contains("MISS my_lib"),
        "expected MISS my_lib after include_str! edit:\n{log4}"
    );
    assert!(
        log4.contains("MISS my_bin"),
        "expected MISS my_bin after my_lib changed:\n{log4}"
    );
    assert!(
        log4.contains("HIT  my_macro"),
        "expected HIT my_macro (untouched):\n{log4}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn wrapper_works_with_cargo_incremental_enabled() {
    let root = temp_dir("incremental");
    let cas_dir = root.join("cas");
    let proj = root.join("inc_demo");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"inc_demo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        proj.join("src").join("main.rs"),
        "fn main() { println!(\"v1\"); }\n",
    )
    .unwrap();

    let wrapper = bin_path();

    let run = |target_name: &str| {
        let tdir = root.join(target_name);
        let out = std::process::Command::new("cargo")
            .current_dir(&proj)
            .args(["build", "--quiet"])
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_TARGET_DIR", &tdir)
            .env("RUSTC_WRAPPER", &wrapper)
            .env("FERROJET_CAS_DIR", &cas_dir)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cargo incremental build failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let bin = tdir.join("debug").join(if cfg!(windows) {
            "inc_demo.exe"
        } else {
            "inc_demo"
        });
        let run_out = std::process::Command::new(bin).output().unwrap();
        assert!(run_out.status.success());
        String::from_utf8_lossy(&run_out.stdout).trim().to_string()
    };

    assert_eq!(run("t1"), "v1");
    fs::write(
        proj.join("src").join("main.rs"),
        "fn main() { println!(\"v2\"); }\n",
    )
    .unwrap();
    assert_eq!(run("t1"), "v2");
    assert_eq!(run("t2"), "v2");

    let _ = fs::remove_dir_all(&root);
}
