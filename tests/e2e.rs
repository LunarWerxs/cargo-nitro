use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "cargo-nitro-e2e-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cargo-nitro"))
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
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_STATS_FILE", &stats_file)
            .env("CARGO_NITRO_LOG", "1")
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

    // Verify CARGO_NITRO_STATS_FILE recorded exact MISS/HIT/MISS lines.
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
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_LOG", "1")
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
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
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

#[test]
fn e2e_fast_release_tiered_and_thinlto_cache() {
    let root = temp_dir("fast-release");
    let cas_dir = root.join("cas");
    let ws = root.join("ws");
    fs::create_dir_all(ws.join("lib_a").join("src")).unwrap();
    fs::create_dir_all(ws.join("app").join("src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"lib_a\", \"app\"]\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_a").join("Cargo.toml"),
        "[package]\nname = \"lib_a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32) -> i32 { x.wrapping_mul(3).wrapping_add(1) }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app").join("Cargo.toml"),
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app").join("src").join("main.rs"),
        "fn main() { println!(\"{}\", lib_a::compute(10)); }\n",
    )
    .unwrap();

    let wrapper = bin_path();
    let run_rel = |target_name: &str| {
        let tdir = root.join(target_name);
        let out = std::process::Command::new(&wrapper)
            .current_dir(&ws)
            .args(["build", "--fast-release", "--workspace"])
            .env("CARGO_TARGET_DIR", &tdir)
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_LOG", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "fast-release ({target_name}) failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        let bin = tdir
            .join("release")
            .join(if cfg!(windows) { "app.exe" } else { "app" });
        let run_out = std::process::Command::new(bin).output().unwrap();
        assert!(run_out.status.success());
        (
            String::from_utf8_lossy(&run_out.stdout).trim().to_string(),
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    let (v1, log1) = run_rel("t1");
    assert_eq!(v1, "31");
    assert!(log1.contains("MISS lib_a"), "expected MISS lib_a:\n{log1}");
    assert!(log1.contains("MISS app"), "expected MISS app:\n{log1}");

    // ThinLTO cache directory must exist and contain at least one cached object.
    let thinlto_dir = cas_dir.join("thinlto");
    assert!(thinlto_dir.is_dir(), "thinlto cache dir missing");
    let has_cache_files = fs::read_dir(&thinlto_dir)
        .unwrap()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("llvmcache-"));
    assert!(has_cache_files, "expected llvmcache-* files in thinlto dir");

    // Clean target t2 must hit CAS for both crates.
    let (v2, log2) = run_rel("t2");
    assert_eq!(v2, "31");
    assert!(log2.contains("HIT  lib_a"), "expected HIT lib_a:\n{log2}");
    assert!(log2.contains("HIT  app"), "expected HIT app:\n{log2}");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_cc_wrapper_caches_c_compile_and_invalidates_on_header_edit() {
    let root = temp_dir("cc-e2e");
    let cas_dir = root.join("cas");
    let src_dir = root.join("cproj");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("val.h"), "#define MAGIC 11\n").unwrap();
    fs::write(
        src_dir.join("unit.c"),
        "#include \"val.h\"\nint get_magic(void) { return MAGIC; }\n",
    )
    .unwrap();

    // Find a working C compiler on the host (gcc/clang or MSVC cl.exe).
    type ArgsBuilder<'a> = Box<dyn Fn(&PathBuf) -> Vec<String> + 'a>;
    let (compiler, args_for): (&str, ArgsBuilder<'_>) = if cfg!(windows) {
        if std::process::Command::new("cl.exe")
            .arg("/?")
            .output()
            .is_ok()
        {
            (
                "cl.exe",
                Box::new(|obj: &PathBuf| {
                    vec![
                        "/nologo".to_string(),
                        "/O2".to_string(),
                        "/Z7".to_string(),
                        "/c".to_string(),
                        format!("/Fo{}", obj.display()),
                        src_dir.join("unit.c").to_string_lossy().to_string(),
                    ]
                }),
            )
        } else if std::process::Command::new("clang")
            .arg("--version")
            .output()
            .is_ok()
        {
            (
                "clang",
                Box::new(|obj: &PathBuf| {
                    vec![
                        "-O2".to_string(),
                        "-c".to_string(),
                        "-o".to_string(),
                        obj.to_string_lossy().to_string(),
                        src_dir.join("unit.c").to_string_lossy().to_string(),
                    ]
                }),
            )
        } else {
            eprintln!("skipping e2e_cc_wrapper: neither cl.exe nor clang on PATH");
            let _ = fs::remove_dir_all(&root);
            return;
        }
    } else {
        (
            "cc",
            Box::new(|obj: &PathBuf| {
                vec![
                    "-O2".to_string(),
                    "-c".to_string(),
                    "-o".to_string(),
                    obj.to_string_lossy().to_string(),
                    src_dir.join("unit.c").to_string_lossy().to_string(),
                ]
            }),
        )
    };

    let wrapper = bin_path();
    let run_cc = |obj_name: &str| {
        // Sources written in the last few milliseconds are never cached, by design.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let obj = root.join(obj_name);
        let out = std::process::Command::new(&wrapper)
            .arg("--cc-wrapper")
            .arg(compiler)
            .args(args_for(&obj))
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_LOG", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cc-wrapper failed ({obj_name}):\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(obj.is_file(), "expected output obj at {}", obj.display());
        String::from_utf8_lossy(&out.stderr).to_string()
    };

    let log1 = run_cc("u1.obj");
    assert!(log1.contains("CC-MISS unit.c"), "expected CC-MISS:\n{log1}");

    let log2 = run_cc("u2.obj");
    assert!(log2.contains("CC-HIT  unit.c"), "expected CC-HIT:\n{log2}");

    // Header edit must invalidate preprocessor-keyed cache entry.
    fs::write(src_dir.join("val.h"), "#define MAGIC 99\n").unwrap();
    let log3 = run_cc("u3.obj");
    assert!(
        log3.contains("CC-MISS unit.c"),
        "expected CC-MISS after header edit:\n{log3}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_early_cutoff_skips_downstream_on_body_edit_and_catches_sig_edit() {
    let driver_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("driver")
        .join("target")
        .join("release")
        .join(if cfg!(windows) {
            "nitro-driver.exe"
        } else {
            "nitro-driver"
        });
    if !driver_path.is_file() {
        eprintln!(
            "skipping early cutoff e2e: driver not built at {}",
            driver_path.display()
        );
        return;
    }

    let root = temp_dir("early-cutoff");
    let cas_dir = root.join("cas");
    let tdir = root.join("target");
    let ws = root.join("ws");

    fs::create_dir_all(ws.join("lib_a").join("src")).unwrap();
    fs::create_dir_all(ws.join("lib_b").join("src")).unwrap();
    fs::create_dir_all(ws.join("app_bin").join("src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"lib_a\", \"lib_b\", \"app_bin\"]\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_a").join("Cargo.toml"),
        "[package]\nname = \"lib_a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n\n\
         #[inline]\n\
         pub fn inl(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_b").join("Cargo.toml"),
        "[package]\nname = \"lib_b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_b").join("src").join("lib.rs"),
        "pub fn run(x: i32) -> i32 { lib_a::compute(x) + lib_a::inl(x) }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app_bin").join("Cargo.toml"),
        "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlib_b = { path = \"../lib_b\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app_bin").join("src").join("main.rs"),
        "fn main() { println!(\"{}\", lib_b::run(10)); }\n",
    )
    .unwrap();

    let wrapper = bin_path();
    let run_build = || {
        let out = std::process::Command::new(&wrapper)
            .current_dir(&ws)
            .args([
                "build",
                "--workspace",
                "--fast-cold",
                "--driver",
                &driver_path.to_string_lossy(),
            ])
            .env("CARGO_TARGET_DIR", &tdir)
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_EARLY_CUTOFF", "1")
            .env("CARGO_NITRO_LOG", "1")
            .output()
            .unwrap();
        let stdout_val = if out.status.success() {
            let bin = tdir.join("debug").join(if cfg!(windows) {
                "app_bin.exe"
            } else {
                "app_bin"
            });
            let r = std::process::Command::new(bin).output().unwrap();
            assert!(r.status.success());
            String::from_utf8_lossy(&r.stdout).trim().to_string()
        } else {
            String::new()
        };
        (
            out.status.success(),
            stdout_val,
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    // 1. Cold build: compute(10)=11, inl(10)=20 -> 31.
    let (ok1, v1, log1) = run_build();
    assert!(ok1, "cold build failed:\n{log1}");
    assert_eq!(v1, "31");
    assert!(log1.contains("MISS lib_a"), "log1:\n{log1}");
    assert!(log1.contains("MISS lib_b"), "log1:\n{log1}");

    // 2. Edit concrete function body in lib_a (adding lines + local binding).
    // lib_a MUST MISS, lib_b MUST HIT (early cutoff!), app_bin MUST relink with 0 E0460 -> 41.
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32) -> i32 {\n    let bonus = 10;\n    let tmp = x + 1;\n    tmp + bonus\n}\n\n\
         #[inline]\n\
         pub fn inl(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    let (ok2, v2, log2) = run_build();
    assert!(ok2, "body-edit rebuild failed:\n{log2}");
    assert_eq!(v2, "41", "wrong output on body edit:\n{log2}");
    assert!(log2.contains("MISS lib_a"), "expected MISS lib_a:\n{log2}");
    assert!(
        log2.contains("HIT  lib_b"),
        "expected EARLY CUTOFF HIT lib_b:\n{log2}"
    );
    assert!(
        !log2.contains("E0460"),
        "must not emit E0460 mismatch:\n{log2}"
    );

    // 3. Edit #[inline] body -> lib_b MUST MISS (no stale inlined code) -> 51.
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32) -> i32 {\n    let bonus = 10;\n    let tmp = x + 1;\n    tmp + bonus\n}\n\n\
         #[inline]\n\
         pub fn inl(x: i32) -> i32 { x * 3 }\n",
    )
    .unwrap();
    let (ok3, v3, log3) = run_build();
    assert!(ok3, "inline-edit rebuild failed:\n{log3}");
    assert_eq!(v3, "51", "wrong output on inline edit:\n{log3}");
    assert!(log3.contains("MISS lib_b"), "expected MISS lib_b:\n{log3}");

    // 4. Breaking pub signature edit -> MUST fail closed (exit != 0).
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32, y: i32) -> i32 { x + y }\n\n\
         #[inline]\n\
         pub fn inl(x: i32) -> i32 { x * 3 }\n",
    )
    .unwrap();
    let (ok4, _, log4) = run_build();
    assert!(!ok4, "breaking signature edit must fail closed:\n{log4}");
    assert!(
        !log4.contains("HIT  lib_b"),
        "lib_b must NOT hit CAS on breaking signature edit:\n{log4}"
    );
    assert!(
        log4.contains("E0061"),
        "expected exact rustc E0061 signature error in lib_b:\n{log4}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_stub_check_catches_edited_file_error_and_stubs_siblings() {
    let driver_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("driver")
        .join("target")
        .join("release")
        .join(if cfg!(windows) {
            "nitro-driver.exe"
        } else {
            "nitro-driver"
        });
    if !driver_path.is_file() {
        eprintln!(
            "skipping stub-check e2e: driver not built at {}",
            driver_path.display()
        );
        return;
    }

    let root = temp_dir("stub-check");
    let cas_dir = root.join("cas");
    let tdir = root.join("target");
    let proj = root.join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();

    fs::write(
        proj.join("Cargo.toml"),
        "[package]\nname = \"stubdemo\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        proj.join("src").join("sibling.rs"),
        "pub fn helper(x: i32) -> i32 {\n    let y = x + 1;\n    y * 2\n}\n",
    )
    .unwrap();
    fs::write(
        proj.join("src").join("lib.rs"),
        "mod sibling;\npub fn entry(x: i32) -> i32 { sibling::helper(x) }\n",
    )
    .unwrap();

    let wrapper = bin_path();
    let run_check = || {
        std::process::Command::new(&wrapper)
            .current_dir(&proj)
            .args([
                "check",
                "--fast-cold",
                "--driver",
                &driver_path.to_string_lossy(),
            ])
            .env("CARGO_TARGET_DIR", &tdir)
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_LOG", "1")
            .output()
            .unwrap()
    };

    // 1. First check succeeds and writes `.cargo-nitro-last-check`.
    let out1 = run_check();
    assert!(
        out1.status.success(),
        "initial check failed:\n{}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(tdir.join(".cargo-nitro-last-check").is_file());

    // Sleep slightly so edited file mtime is strictly >= last check marker.
    std::thread::sleep(std::time::Duration::from_millis(50));

    // 2. Introduce a type error in lib.rs while leaving sibling.rs untouched.
    fs::write(
        proj.join("src").join("lib.rs"),
        "mod sibling;\npub fn entry(x: i32) -> i32 { let _s: &str = sibling::helper(x); 0 }\n",
    )
    .unwrap();
    let out2 = run_check();
    let log2 = String::from_utf8_lossy(&out2.stderr);
    assert!(!out2.status.success(), "type error must be caught:\n{log2}");
    assert!(
        log2.contains("stubbed_files=1"),
        "expected sibling.rs to be stubbed:\n{log2}"
    );

    // 3. Fix lib.rs -> must pass cleanly with sibling still stubbed.
    fs::write(
        proj.join("src").join("lib.rs"),
        "mod sibling;\npub fn entry(x: i32) -> i32 { sibling::helper(x) + 1 }\n",
    )
    .unwrap();
    let out3 = run_check();
    let log3 = String::from_utf8_lossy(&out3.stderr);
    assert!(out3.status.success(), "fixed check failed:\n{log3}");
    assert!(
        log3.contains("stubbed_files=1"),
        "expected sibling.rs to be stubbed:\n{log3}"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn e2e_link_only_fast_path_on_upstream_body_edit() {
    let driver_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("driver")
        .join("target")
        .join("release")
        .join(if cfg!(windows) {
            "nitro-driver.exe"
        } else {
            "nitro-driver"
        });
    if !driver_path.is_file() {
        eprintln!(
            "skipping link-only e2e: driver not built at {}",
            driver_path.display()
        );
        return;
    }

    let root = temp_dir("link-only");
    let cas_dir = root.join("cas");
    let tdir = root.join("target");
    let ws = root.join("ws");

    fs::create_dir_all(ws.join("lib_a").join("src")).unwrap();
    fs::create_dir_all(ws.join("lib_b").join("src")).unwrap();
    fs::create_dir_all(ws.join("app_bin").join("src")).unwrap();

    fs::write(
        ws.join("Cargo.toml"),
        "[workspace]\nresolver = \"3\"\nmembers = [\"lib_a\", \"lib_b\", \"app_bin\"]\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_a").join("Cargo.toml"),
        "[package]\nname = \"lib_a\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n\n\
         #[inline]\n\
         pub fn inl(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_b").join("Cargo.toml"),
        "[package]\nname = \"lib_b\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlib_a = { path = \"../lib_a\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("lib_b").join("src").join("lib.rs"),
        "pub fn run(x: i32) -> i32 { lib_a::compute(x) + lib_a::inl(x) }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app_bin").join("Cargo.toml"),
        "[package]\nname = \"app_bin\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\nlib_b = { path = \"../lib_b\" }\n",
    )
    .unwrap();
    fs::write(
        ws.join("app_bin").join("src").join("main.rs"),
        "fn main() { println!(\"{}\", lib_b::run(10)); }\n",
    )
    .unwrap();

    let wrapper = bin_path();
    let run_build_in = |tdir: &PathBuf| {
        let out = std::process::Command::new(&wrapper)
            .current_dir(&ws)
            .args([
                "build",
                "--workspace",
                "--fast-cold",
                "--driver",
                &driver_path.to_string_lossy(),
            ])
            .env("CARGO_TARGET_DIR", tdir)
            .env("CARGO_NITRO_CAS_DIR", &cas_dir)
            .env("CARGO_NITRO_EARLY_CUTOFF", "1")
            .env("CARGO_NITRO_LINK_ONLY", "1")
            .env("CARGO_NITRO_LOG", "1")
            .output()
            .unwrap();
        let stdout_val = if out.status.success() {
            let bin = tdir.join("debug").join(if cfg!(windows) {
                "app_bin.exe"
            } else {
                "app_bin"
            });
            let r = std::process::Command::new(bin).output().unwrap();
            assert!(r.status.success());
            String::from_utf8_lossy(&r.stdout).trim().to_string()
        } else {
            String::new()
        };
        (
            out.status.success(),
            stdout_val,
            String::from_utf8_lossy(&out.stderr).to_string(),
        )
    };

    let run_build = || run_build_in(&tdir);

    // 1. Cold build populates CAS + rlink cache: compute(10)=11, inl(10)=20 -> 31.
    let (ok1, v1, log1) = run_build();
    assert!(ok1, "cold build failed:\n{log1}");
    assert_eq!(v1, "31");
    assert!(log1.contains("MISS lib_a"), "log1:\n{log1}");
    assert!(log1.contains("MISS lib_b"), "log1:\n{log1}");

    // 2. Edit concrete function body in lib_a -> MISS lib_a, HIT lib_b, LINK-ONLY app_bin -> 41.
    std::thread::sleep(std::time::Duration::from_millis(50));
    fs::write(
        ws.join("lib_a").join("src").join("lib.rs"),
        "pub fn compute(x: i32) -> i32 {\n    let bonus = 10;\n    let tmp = x + 1;\n    tmp + bonus\n}\n\n\
         #[inline]\n\
         pub fn inl(x: i32) -> i32 { x * 2 }\n",
    )
    .unwrap();
    let (ok2, v2, log2) = run_build();
    assert!(ok2, "body-edit rebuild failed:\n{log2}");
    assert_eq!(v2, "41", "wrong output on body edit:\n{log2}");
    assert!(log2.contains("MISS lib_a"), "expected MISS lib_a:\n{log2}");
    assert!(
        log2.contains("HIT  lib_b"),
        "expected HIT lib_b on body edit:\n{log2}"
    );
    assert!(
        log2.contains("LINK-ONLY app_bin"),
        "expected LINK-ONLY app_bin on body edit:\n{log2}"
    );
    assert!(
        !log2.contains("E0460"),
        "must not emit E0460 mismatch:\n{log2}"
    );

    // 3. A second target directory must not link against the first one's objects.
    let (ok3, v3, log3) = run_build_in(&root.join("target2"));
    assert!(ok3, "build in a second target directory failed:\n{log3}");
    assert_eq!(v3, "41");
    assert!(!log3.contains("error"), "failed link attempt:\n{log3}");

    // 4. A clean rebuild of the first target directory still takes the fast path.
    fs::remove_dir_all(&tdir).unwrap();
    let (ok4, v4, log4) = run_build();
    assert!(ok4, "clean rebuild failed:\n{log4}");
    assert_eq!(v4, "41");
    assert!(log4.contains("LINK-ONLY app_bin"), "log4:\n{log4}");

    let _ = fs::remove_dir_all(&root);
}
