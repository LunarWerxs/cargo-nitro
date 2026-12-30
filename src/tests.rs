use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::cas;
use crate::depfile;
use crate::hash;

fn temp_dir(name: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let d = std::env::temp_dir().join(format!(
        "cargo-nitro-test-{name}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn sha256_nist_vectors() {
    assert_eq!(
        hash::to_hex(&hash::hash_bytes(b"")),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hash::to_hex(&hash::hash_bytes(b"abc")),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn depfile_parser_handles_windows_paths_and_continuations() {
    let raw = "D:\\proj\\target\\debug\\deps\\libfoo.rlib: \\\n\
               D:\\proj\\src\\lib.rs D:\\proj\\src\\my\\ file.rs D:\\proj\\assets\\logo.png\n";
    let deps = depfile::parse_depfile(raw);
    assert_eq!(deps.len(), 3, "deps={deps:?}");
    assert!(deps.contains(&"D:\\proj\\src\\lib.rs".to_string()));
    assert!(deps.contains(&"D:\\proj\\src\\my file.rs".to_string()));
    assert!(deps.contains(&"D:\\proj\\assets\\logo.png".to_string()));
}

#[test]
fn cas_detects_middle_byte_mutation_and_restores_across_targets() {
    let root = temp_dir("cas-soundness");
    let cas_dir = root.join("cas");
    let target_a = root.join("target_a");
    let out_a = target_a.join("debug").join("deps");
    let target_b = root.join("target_b");
    let out_b = target_b.join("debug").join("deps");
    fs::create_dir_all(&out_a).unwrap();
    fs::create_dir_all(&out_b).unwrap();

    // 32 KiB dependency file to confirm full-content hashing catches interior mutations.
    let mut big_dep = vec![0xAAu8; 32768];
    let dep_file = root.join("include_asset.bin");
    fs::write(&dep_file, &big_dep).unwrap();

    let artifact_a = out_a.join("libdemo.rlib");
    fs::write(&artifact_a, b"compiled-bytes-v1").unwrap();

    let deps = vec![dep_file.to_string_lossy().to_string()];
    let norm_a = |p: &str| cas::norm_path(p, &target_a, &out_a);
    let dep_sig = cas::hash_dep_list(&deps, norm_a).unwrap();
    let norm_deps: Vec<String> = deps.iter().map(|p| norm_a(p)).collect();

    let artifacts = [cas::ArtifactSpec {
        path: artifact_a.clone(),
        norm_key: cas::norm_path(&artifact_a.to_string_lossy(), &target_a, &out_a),
        is_depfile: false,
    }];
    cas::store_entry(&cas::StoreRequest {
        cas_dir: &cas_dir,
        primary_key: "deadbeef01",
        dep_sig: &dep_sig,
        norm_deps: &norm_deps,
        env_deps: &[],
        artifacts: &artifacts,
        stdout: b"out",
        stderr: b"err",
        target_root: &target_a,
        out_dir: &out_a,
    })
    .unwrap();

    // Clean target_b restore must HIT with identical bytes.
    let norm_b = |p: &str| cas::norm_path(p, &target_b, &out_b);
    let hit = cas::find_and_restore(&cas_dir, "deadbeef01", &target_b, &out_b, norm_b, |s| {
        s.to_string()
    });
    assert!(hit.is_some(), "expected clean-target CAS hit");
    assert_eq!(
        fs::read(out_b.join("libdemo.rlib")).unwrap(),
        b"compiled-bytes-v1"
    );

    // Flip a single byte dead-center at offset 16384 (same length, same head/tail).
    big_dep[16384] ^= 0x01;
    fs::write(&dep_file, &big_dep).unwrap();
    let miss = cas::find_and_restore(&cas_dir, "deadbeef01", &target_b, &out_b, norm_b, |s| {
        s.to_string()
    });
    assert!(
        miss.is_none(),
        "single middle-byte mutation MUST invalidate CAS entry!"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn rustc_version_digest_is_cached_on_disk() {
    let root = temp_dir("rustc-ver-cache");
    let cas_dir = root.join("cas");
    let rustc_out = std::process::Command::new("rustc")
        .arg("--print")
        .arg("sysroot")
        .output()
        .unwrap();
    assert!(rustc_out.status.success());
    let sysroot = String::from_utf8_lossy(&rustc_out.stdout)
        .trim()
        .to_string();
    let rustc_bin =
        PathBuf::from(sysroot)
            .join("bin")
            .join(if cfg!(windows) { "rustc.exe" } else { "rustc" });
    let rustc_str = rustc_bin.to_string_lossy().to_string();

    let d1 = cas::rustc_version_digest(&rustc_str, &cas_dir).unwrap();
    assert!(
        cas::is_sha256_hex(&d1),
        "digest should be 64-char sha256 hex: {d1}"
    );

    let ver_dir = cas_dir.join("rustc_ver");
    let files: Vec<_> = fs::read_dir(&ver_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(
        files.len(),
        1,
        "expected exactly 1 cache file in rustc_ver/"
    );

    // Second call must return identical digest from cache.
    let d2 = cas::rustc_version_digest(&rustc_str, &cas_dir).unwrap();
    assert_eq!(d1, d2);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn json_stderr_and_depfile_path_rewriting_roundtrip() {
    if cfg!(windows) {
        let target_a = PathBuf::from(r"D:\ws\target_a");
        let out_a = target_a.join("debug").join("deps");
        let target_b = PathBuf::from(r"D:\ws\target_b");
        let out_b = target_b.join("debug").join("deps");

        let json_line = r#"{"$message_type":"artifact","artifact":"D:\\ws\\target_a\\debug\\deps\\libdemo.rlib","emit":"link"}"#;
        let dep_line = r"D:\ws\target_a\debug\deps\libdemo.rlib: D:\ws\src\lib.rs D:\ws\target_a\debug\build\demo-1\out\gen.rs";
        let fwd_line = "warning: emitted D:/ws/target_a/debug/deps/libdemo.rlib";
        let combined = format!("{json_line}\n{dep_line}\n{fwd_line}\n");

        let norm = cas::normalize_text_paths(&combined, &target_a, &out_a);
        assert!(
            norm.contains(r#"<OUT>\\libdemo.rlib"#),
            "json path not normalized: {norm}"
        );
        assert!(
            norm.contains(r"<OUT>\libdemo.rlib:"),
            "depfile out path not normalized: {norm}"
        );
        assert!(
            norm.contains(r"<TARGET>\debug\build\demo-1\out\gen.rs"),
            "depfile target path not normalized: {norm}"
        );
        assert!(
            norm.contains("<OUT>/libdemo.rlib"),
            "forward-slash path not normalized: {norm}"
        );
        assert!(
            !norm.contains("target_a"),
            "stale target_a remained in normalized text: {norm}"
        );

        let restored = cas::rewrite_text_paths(&norm, &target_b, &out_b);
        let expected_json = r#"{"$message_type":"artifact","artifact":"D:\\ws\\target_b\\debug\\deps\\libdemo.rlib","emit":"link"}"#;
        let expected_dep = r"D:\ws\target_b\debug\deps\libdemo.rlib: D:\ws\src\lib.rs D:\ws\target_b\debug\build\demo-1\out\gen.rs";
        let expected_fwd = r"warning: emitted D:\ws\target_b\debug\deps/libdemo.rlib";
        assert!(
            restored.contains(expected_json),
            "json line restore mismatch: {restored}"
        );
        assert!(
            restored.contains(expected_dep),
            "dep line restore mismatch: {restored}"
        );
        assert!(
            restored.contains(expected_fwd),
            "fwd line restore mismatch: {restored}"
        );
        assert!(
            !restored.contains("<OUT>") && !restored.contains("<TARGET>"),
            "tokens left unrewritten: {restored}"
        );
    } else {
        let target_a = PathBuf::from("/ws/target_a");
        let out_a = target_a.join("debug").join("deps");
        let target_b = PathBuf::from("/ws/target_b");
        let out_b = target_b.join("debug").join("deps");

        let json_line = r#"{"$message_type":"artifact","artifact":"/ws/target_a/debug/deps/libdemo.rlib","emit":"link"}"#;
        let dep_line = "/ws/target_a/debug/deps/libdemo.rlib: /ws/src/lib.rs /ws/target_a/debug/build/demo-1/out/gen.rs";
        let combined = format!("{json_line}\n{dep_line}\n");

        let norm = cas::normalize_text_paths(&combined, &target_a, &out_a);
        assert!(
            norm.contains(r#"<OUT>/libdemo.rlib""#),
            "json path not normalized: {norm}"
        );
        assert!(
            norm.contains("<OUT>/libdemo.rlib:"),
            "depfile out path not normalized: {norm}"
        );
        assert!(
            norm.contains("<TARGET>/debug/build/demo-1/out/gen.rs"),
            "depfile target path not normalized: {norm}"
        );
        assert!(
            !norm.contains("target_a"),
            "stale target_a remained in normalized text: {norm}"
        );

        let restored = cas::rewrite_text_paths(&norm, &target_b, &out_b);
        let expected_json = r#"{"$message_type":"artifact","artifact":"/ws/target_b/debug/deps/libdemo.rlib","emit":"link"}"#;
        let expected_dep = "/ws/target_b/debug/deps/libdemo.rlib: /ws/src/lib.rs /ws/target_b/debug/build/demo-1/out/gen.rs";
        assert!(
            restored.contains(expected_json),
            "json line restore mismatch: {restored}"
        );
        assert!(
            restored.contains(expected_dep),
            "dep line restore mismatch: {restored}"
        );
        assert!(
            !restored.contains("<OUT>") && !restored.contains("<TARGET>"),
            "tokens left unrewritten: {restored}"
        );
    }
}

#[test]
fn resolve_rustc_path_populates_disk_cache() {
    let resolved = crate::launcher::resolve_rustc_path(None).expect("expected resolved rustc path");
    assert!(
        resolved.is_file(),
        "resolved rustc does not exist: {}",
        resolved.display()
    );

    let root = temp_dir("resolve-rustc-cache");
    let cas_dir = root.join("cas");
    let d = cas::rustc_version_digest(&resolved.to_string_lossy(), &cas_dir).unwrap();
    assert!(cas::is_sha256_hex(&d));

    let ver_dir = cas_dir.join("rustc_ver");
    let files: Vec<_> = fs::read_dir(&ver_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .collect();
    assert_eq!(
        files.len(),
        1,
        "expected 1 rustc_ver cache file for {}",
        resolved.display()
    );
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn primary_key_strips_incremental_and_normalizes_target_paths() {
    let target_a = PathBuf::from(if cfg!(windows) {
        r"D:\wt_a\target"
    } else {
        "/wt_a/target"
    });
    let out_a = target_a.join("debug").join("deps");
    let target_b = PathBuf::from(if cfg!(windows) {
        r"D:\wt_b\target"
    } else {
        "/wt_b/target"
    });
    let out_b = target_b.join("debug").join("deps");

    let args_a = vec![
        "--crate-name".to_string(),
        "demo".to_string(),
        "-C".to_string(),
        format!(
            "incremental={}",
            target_a.join("debug").join("incremental").display()
        ),
        "-L".to_string(),
        format!("dependency={}", out_a.display()),
        "-L".to_string(),
        format!(
            "native={}",
            target_a
                .join("debug")
                .join("build")
                .join("demo-1")
                .join("out")
                .display()
        ),
        "--out-dir".to_string(),
        out_a.to_string_lossy().to_string(),
    ];
    let args_b = vec![
        "--crate-name".to_string(),
        "demo".to_string(),
        format!(
            "-Cincremental={}",
            target_b.join("debug").join("incremental").display()
        ),
        "-L".to_string(),
        format!("dependency={}", out_b.display()),
        "-L".to_string(),
        format!(
            "native={}",
            target_b
                .join("debug")
                .join("build")
                .join("demo-1")
                .join("out")
                .display()
        ),
        "--out-dir".to_string(),
        out_b.to_string_lossy().to_string(),
    ];

    let k1 = crate::wrapper::compute_primary_key("abc", &args_a, &target_a, &out_a).unwrap();
    let k2 = crate::wrapper::compute_primary_key("abc", &args_b, &target_b, &out_b).unwrap();
    assert_eq!(
        k1, k2,
        "primary keys must match across worktrees/target dirs and incremental flag forms"
    );
}

#[test]
fn cargo_lock_detects_exact_windows_0622() {
    let lock_hit = "[[package]]\nname = \"windows-sys\"\nversion = \"0.60.2\"\n\n[[package]]\nname = \"windows\"\nversion = \"0.62.2\"\n";
    assert!(crate::launcher::lock_text_has_package(
        lock_hit, "windows", "0.62.2"
    ));

    let lock_wrong_ver = "[[package]]\nname = \"windows\"\nversion = \"0.58.0\"\n";
    assert!(!crate::launcher::lock_text_has_package(
        lock_wrong_ver,
        "windows",
        "0.62.2"
    ));

    let lock_other = "[[package]]\nname = \"windows-core\"\nversion = \"0.62.2\"\n";
    assert!(!crate::launcher::lock_text_has_package(
        lock_other, "windows", "0.62.2"
    ));
}

#[test]
fn norm_path_respects_directory_boundaries() {
    let target = PathBuf::from(if cfg!(windows) { r"D:\wt\t1" } else { "/wt/t1" });
    let out = target.join("debug").join("deps");

    let inside_out = out.join("libfoo.rlib").to_string_lossy().to_string();
    assert_eq!(
        cas::norm_path(&inside_out, &target, &out),
        "<OUT>/libfoo.rlib"
    );

    let inside_target = target
        .join("debug")
        .join("build")
        .join("a-1")
        .to_string_lossy()
        .to_string();
    assert_eq!(
        cas::norm_path(&inside_target, &target, &out),
        "<TARGET>/debug/build/a-1"
    );

    // Sibling prefix `/wt/t10` MUST NOT be rewritten to `<TARGET>0`.
    let sibling_target = if cfg!(windows) {
        r"D:\wt\t10\debug\deps\libfoo.rlib"
    } else {
        "/wt/t10/debug/deps/libfoo.rlib"
    };
    let norm_sib = cas::norm_path(sibling_target, &target, &out);
    assert!(
        !norm_sib.starts_with("<TARGET>"),
        "sibling prefix wrongly normalized: {norm_sib}"
    );

    let sibling_out = if cfg!(windows) {
        r"D:\wt\t1\debug\deps2\libfoo.rlib"
    } else {
        "/wt/t1/debug/deps2/libfoo.rlib"
    };
    let norm_sib_out = cas::norm_path(sibling_out, &target, &out);
    assert!(
        !norm_sib_out.starts_with("<OUT>"),
        "sibling out prefix wrongly normalized: {norm_sib_out}"
    );
    assert_eq!(norm_sib_out, "<TARGET>/debug/deps2/libfoo.rlib");
}

#[test]
fn infer_target_root_handles_classic_and_cargo_1100_layouts() {
    let cases = if cfg!(windows) {
        vec![
            (r"D:\bench\t1\debug\deps", r"D:\bench\t1"),
            (
                r"D:\bench\t1\x86_64-pc-windows-msvc\debug\deps",
                r"D:\bench\t1",
            ),
            (r"D:\bench\t1\debug\build\proc-macro2-abc", r"D:\bench\t1"),
            (
                r"D:\bench\t1\debug\build\proc-macro2\9524b740fb034c7c\out",
                r"D:\bench\t1",
            ),
            (
                r"D:\bench\t1f-t-opt1\debug\build\block-buffer\19f49307238464a3\out",
                r"D:\bench\t1f-t-opt1",
            ),
            (
                r"D:\bench\t1\x86_64-pc-windows-msvc\release\build\windows\1234abcd\out",
                r"D:\bench\t1",
            ),
            (r"D:\bench\t1\debug", r"D:\bench\t1"),
        ]
    } else {
        vec![
            ("/bench/t1/debug/deps", "/bench/t1"),
            ("/bench/t1/x86_64-unknown-linux-gnu/debug/deps", "/bench/t1"),
            ("/bench/t1/debug/build/proc-macro2-abc", "/bench/t1"),
            (
                "/bench/t1/debug/build/proc-macro2/9524b740fb034c7c/out",
                "/bench/t1",
            ),
            (
                "/bench/t1f-t-opt1/debug/build/block-buffer/19f49307238464a3/out",
                "/bench/t1f-t-opt1",
            ),
            (
                "/bench/t1/x86_64-unknown-linux-gnu/release/build/windows/1234abcd/out",
                "/bench/t1",
            ),
            ("/bench/t1/debug", "/bench/t1"),
        ]
    };
    for (input, expected) in cases {
        let got = crate::wrapper::infer_target_root(&PathBuf::from(input));
        assert_eq!(got, PathBuf::from(expected), "failed for {input}");
    }
}

#[test]
fn primary_key_matches_pipelined_rmeta_and_warm_rlib_for_rlib_crate() {
    let root = temp_dir("pipelined-rmeta");
    let target = root.join("t1");
    let out = target.join("debug").join("deps");
    fs::create_dir_all(&out).unwrap();

    let dep_rmeta = out.join("libdep-abc.rmeta");
    let dep_rlib = out.join("libdep-abc.rlib");
    fs::write(&dep_rmeta, b"meta-bytes").unwrap();
    fs::write(&dep_rlib, b"full-rlib-bytes-different-length").unwrap();

    let mk_args = |crate_type: &str, dep: &PathBuf| {
        vec![
            "--crate-name".to_string(),
            "consumer".to_string(),
            "--crate-type".to_string(),
            crate_type.to_string(),
            "--emit=dep-info,metadata,link".to_string(),
            "--extern".to_string(),
            format!("dep={}", dep.display()),
            "--out-dir".to_string(),
            out.to_string_lossy().to_string(),
        ]
    };

    // rlib crate: pipelined `.rmeta` and warm `.rlib` MUST yield the exact same primary key.
    let k_rlib_meta =
        crate::wrapper::compute_primary_key("v", &mk_args("rlib", &dep_rmeta), &target, &out)
            .unwrap();
    let k_rlib_full =
        crate::wrapper::compute_primary_key("v", &mk_args("rlib", &dep_rlib), &target, &out)
            .unwrap();
    assert_eq!(
        k_rlib_meta, k_rlib_full,
        "rlib crate must match pipelined .rmeta and warm .rlib"
    );

    // bin crate: MUST still hash the full `.rlib` bytes (different from `.rmeta`).
    let k_bin_meta =
        crate::wrapper::compute_primary_key("v", &mk_args("bin", &dep_rmeta), &target, &out)
            .unwrap();
    let k_bin_full =
        crate::wrapper::compute_primary_key("v", &mk_args("bin", &dep_rlib), &target, &out)
            .unwrap();
    assert_ne!(
        k_bin_meta, k_bin_full,
        "bin crate must hash full .rlib, not .rmeta"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn cas_lru_eviction_enforces_size_cap_and_keeps_recently_used() {
    let root = temp_dir("cas-lru");
    let cas_dir = root.join("cas");
    let target = root.join("target");
    let out = target.join("debug").join("deps");
    fs::create_dir_all(&out).unwrap();

    let make_entry = |pk: &str, byte_val: u8, ts: u64| {
        let dep = root.join(format!("dep_{pk}.txt"));
        fs::write(&dep, format!("dep-{pk}")).unwrap();
        let art = out.join(format!("lib{pk}.rlib"));
        fs::write(&art, vec![byte_val; 1024]).unwrap();
        let deps = vec![dep.to_string_lossy().to_string()];
        let norm = |p: &str| cas::norm_path(p, &target, &out);
        let sig = cas::hash_dep_list(&deps, norm).unwrap();
        let norm_deps: Vec<String> = deps.iter().map(|p| norm(p)).collect();
        let artifacts = [cas::ArtifactSpec {
            path: art.clone(),
            norm_key: norm(&art.to_string_lossy()),
            is_depfile: false,
        }];
        cas::store_entry(&cas::StoreRequest {
            cas_dir: &cas_dir,
            primary_key: pk,
            dep_sig: &sig,
            norm_deps: &norm_deps,
            env_deps: &[],
            artifacts: &artifacts,
            stdout: b"",
            stderr: b"",
            target_root: &target,
            out_dir: &out,
        })
        .unwrap();
        let edir = cas::primary_dir(&cas_dir, pk).join(&sig);
        fs::write(edir.join(".last_used"), format!("{ts}\n")).unwrap();
        (sig, edir)
    };

    // 3 entries of 1024 bytes each (3072 total).
    // e1 starts oldest (100), e2 is middle (200), e3 is newest (300).
    let (_, e1_dir) = make_entry("pk1001", 1, 100);
    let (_, e2_dir) = make_entry("pk2002", 2, 200);
    let (_, e3_dir) = make_entry("pk3003", 3, 300);

    // Hit e1 to refresh its `.last_used` timestamp to now (> 300).
    let norm = |p: &str| cas::norm_path(p, &target, &out);
    assert!(
        cas::find_and_restore(&cas_dir, "pk1001", &target, &out, norm, |s| s.to_string()).is_some()
    );

    // Prune with cap 2500 bytes (target 85% = 2125 bytes -> must drop at least 1 entry: 3072 -> 2048).
    let (removed, freed) = cas::prune_to_limit(&cas_dir, 2500).unwrap();
    assert_eq!(removed, 1, "expected exactly 1 evicted entry");
    assert_eq!(freed, 1024);

    // e2 (ts=200) must be evicted; e1 (refreshed on hit) and e3 (ts=300) must survive.
    assert!(
        !e2_dir.exists(),
        "oldest untouched entry e2 should be evicted"
    );
    assert!(e1_dir.exists(), "recently hit entry e1 must be preserved");
    assert!(e3_dir.exists(), "newest entry e3 must be preserved");

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn strip_cargo_subcommand_prefix_works() {
    let with_prefix = vec!["nitro".to_string(), "status".to_string()];
    assert_eq!(
        crate::strip_cargo_subcommand_prefix(&with_prefix),
        &["status".to_string()]
    );

    let without_prefix = vec!["build".to_string(), "--release".to_string()];
    assert_eq!(
        crate::strip_cargo_subcommand_prefix(&without_prefix),
        &["build".to_string(), "--release".to_string()]
    );
}

#[test]
fn default_cas_dir_respects_env_override() {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prev = std::env::var_os("CARGO_NITRO_CAS_DIR");
    let custom = if cfg!(windows) {
        r"C:\custom-fj-cas"
    } else {
        "/tmp/custom-fj-cas"
    };
    unsafe {
        std::env::set_var("CARGO_NITRO_CAS_DIR", custom);
    }
    let got = cas::default_cas_dir(None);
    match prev {
        Some(v) => unsafe { std::env::set_var("CARGO_NITRO_CAS_DIR", v) },
        None => unsafe { std::env::remove_var("CARGO_NITRO_CAS_DIR") },
    }
    assert_eq!(got, PathBuf::from(custom));
}

#[test]
fn response_file_expansion_normalizes_primary_key() {
    let root = temp_dir("rsp-expand");
    let target_a = root.join("t_a");
    let out_a = target_a.join("debug").join("deps");
    let target_b = root.join("t_b");
    let out_b = target_b.join("debug").join("deps");
    fs::create_dir_all(&out_a).unwrap();
    fs::create_dir_all(&out_b).unwrap();

    let rsp_a = root.join("a.rsp");
    let rsp_b = root.join("b.rsp");
    fs::write(
        &rsp_a,
        format!(
            "--crate-name\ndemo\n--out-dir\n{}\n-C\nincremental={}/inc\n--emit=link\n",
            out_a.display(),
            target_a.display()
        ),
    )
    .unwrap();
    fs::write(
        &rsp_b,
        format!(
            "--crate-name\ndemo\n--out-dir\n{}\n--emit=link\n",
            out_b.display()
        ),
    )
    .unwrap();

    let args_a = vec![format!("@{}", rsp_a.display())];
    let args_b = vec![format!("@{}", rsp_b.display())];
    let ka = crate::wrapper::compute_primary_key("rustc-v1", &args_a, &target_a, &out_a).unwrap();
    let kb = crate::wrapper::compute_primary_key("rustc-v1", &args_b, &target_b, &out_b).unwrap();
    assert_eq!(
        ka, kb,
        "expanded @rsp keys should match across targets and incremental flags"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn env_dep_roundtrip_distinguishes_unset_and_empty() {
    let raw = "# env-dep:FOO_UNSET\n# env-dep:FOO_EMPTY=\n# env-dep:FOO_VAL=a\\nb\\\\c\\t\\0\nout.rlib: src/lib.rs\n";
    let deps = depfile::parse_env_deps(raw);
    assert_eq!(
        deps,
        vec![
            ("FOO_EMPTY".to_string(), Some(String::new())),
            ("FOO_UNSET".to_string(), None),
            ("FOO_VAL".to_string(), Some("a\nb\\c\t\0".to_string())),
        ]
    );
    let encoded = depfile::encode_env_deps(&deps);
    assert_eq!(depfile::decode_env_deps(&encoded), deps);
}

#[test]
fn verbatim_and_lexical_path_normalization() {
    assert_eq!(
        cas::strip_windows_verbatim(r"\\?\D:\proj\src\lib.rs"),
        r"D:\proj\src\lib.rs"
    );
    assert_eq!(
        cas::strip_windows_verbatim(r"//?/c:/proj/src/lib.rs"),
        r"c:/proj/src/lib.rs"
    );
    assert_eq!(
        cas::strip_windows_verbatim(r"\\?\UNC\server\share\dir"),
        r"\\?\UNC\server\share\dir"
    );

    assert_eq!(
        cas::normalize_lexical(r"\\?\d:\wt\a\..\b\.\c.rs"),
        "D:/wt/b/c.rs"
    );
    assert_eq!(cas::normalize_lexical("/wt/a/../b/./c.rs"), "/wt/b/c.rs");
    assert_eq!(
        cas::normalize_lexical(r"\\?\UNC\srv\share\a\..\b"),
        "//?/UNC/srv/share/b"
    );

    let target = PathBuf::from(if cfg!(windows) {
        r"\\?\D:\wt\t1"
    } else {
        "/wt/t1"
    });
    let out = target.join("debug").join("deps");
    let sample = if cfg!(windows) {
        r"d:\wt\t1\debug\..\debug\deps\libfoo.rlib"
    } else {
        "/wt/t1/debug/../debug/deps/libfoo.rlib"
    };
    assert_eq!(cas::norm_path(sample, &target, &out), "<OUT>/libfoo.rlib");
}

#[test]
fn parallel_hash_dep_list_detects_mutation() {
    let root = temp_dir("par-hash");
    let mut deps = Vec::new();
    for i in 0..8 {
        let p = root.join(format!("f{i}.rs"));
        fs::write(&p, format!("pub const V{i}: usize = {i};")).unwrap();
        deps.push(p.to_string_lossy().to_string());
    }
    let norm = |p: &str| p.to_string();
    let d1 = cas::hash_dep_list(&deps, norm).unwrap();
    let d2 = cas::hash_dep_list(&deps, norm).unwrap();
    assert_eq!(d1, d2);

    fs::write(&deps[6], "pub const V6: usize = 999;").unwrap();
    let d3 = cas::hash_dep_list(&deps, norm).unwrap();
    assert_ne!(d1, d3);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn plan_prune_supports_ttl_without_deleting() {
    let root = temp_dir("prune-plan");
    let cas_dir = root.join("cas");
    let target = root.join("target");
    let out = target.join("debug").join("deps");
    fs::create_dir_all(&out).unwrap();

    let dep = root.join("d.rs");
    fs::write(&dep, "fn main() {}").unwrap();
    let art = out.join("libold.rlib");
    fs::write(&art, vec![7u8; 512]).unwrap();
    let deps = vec![dep.to_string_lossy().to_string()];
    let norm = |p: &str| cas::norm_path(p, &target, &out);
    let sig = cas::hash_dep_list(&deps, norm).unwrap();
    let norm_deps: Vec<String> = deps.iter().map(|p| norm(p)).collect();
    let artifacts = [cas::ArtifactSpec {
        path: art.clone(),
        norm_key: norm(&art.to_string_lossy()),
        is_depfile: false,
    }];
    cas::store_entry(&cas::StoreRequest {
        cas_dir: &cas_dir,
        primary_key: "old001",
        dep_sig: &sig,
        norm_deps: &norm_deps,
        env_deps: &[],
        artifacts: &artifacts,
        stdout: b"",
        stderr: b"",
        target_root: &target,
        out_dir: &out,
    })
    .unwrap();
    let edir = cas::primary_dir(&cas_dir, "old001").join(&sig);
    fs::write(edir.join(".last_used"), "10\n").unwrap();

    let plan = cas::plan_prune(&cas_dir, 0, Some(60)).unwrap();
    assert_eq!(plan.to_remove.len(), 1);
    assert_eq!(plan.freed_bytes, 512);
    assert!(edir.exists(), "plan_prune must not delete entries");

    let (removed, freed) = cas::prune_with_policy(&cas_dir, 0, Some(60)).unwrap();
    assert_eq!(removed, 1);
    assert_eq!(freed, 512);
    assert!(!edir.exists());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn metadata_only_emit_detection() {
    let check_args = vec![
        "--crate-name".to_string(),
        "demo".to_string(),
        "--emit=dep-info,metadata".to_string(),
    ];
    assert!(crate::wrapper::is_metadata_only(&check_args));

    let build_args = vec![
        "--crate-name".to_string(),
        "demo".to_string(),
        "--emit".to_string(),
        "dep-info,metadata,link".to_string(),
    ];
    assert!(!crate::wrapper::is_metadata_only(&build_args));
}

#[test]
fn cas_strict_verify_handles_size_match_and_corruption() {
    let root = temp_dir("cas-size-check");
    let cas_dir = root.join("cas");
    let target = root.join("target");
    let out = target.join("debug").join("deps");
    fs::create_dir_all(&out).unwrap();

    let dep = root.join("d.rs");
    fs::write(&dep, "fn a() {}").unwrap();
    let art = out.join("libsz.rlib");
    fs::write(&art, b"abcdefgh").unwrap();
    let deps = vec![dep.to_string_lossy().to_string()];
    let norm = |p: &str| cas::norm_path(p, &target, &out);
    let sig = cas::hash_dep_list(&deps, norm).unwrap();
    let norm_deps: Vec<String> = deps.iter().map(|p| norm(p)).collect();
    let artifacts = [cas::ArtifactSpec {
        path: art.clone(),
        norm_key: norm(&art.to_string_lossy()),
        is_depfile: false,
    }];
    cas::store_entry(&cas::StoreRequest {
        cas_dir: &cas_dir,
        primary_key: "sz0001",
        dep_sig: &sig,
        norm_deps: &norm_deps,
        env_deps: &[],
        artifacts: &artifacts,
        stdout: b"",
        stderr: b"",
        target_root: &target,
        out_dir: &out,
    })
    .unwrap();

    // Truncating stored blob must fail size check even without CARGO_NITRO_STRICT_VERIFY=1.
    let blob = cas::primary_dir(&cas_dir, "sz0001")
        .join(&sig)
        .join("art")
        .join("0");
    fs::write(&blob, b"abc").unwrap();
    assert!(
        cas::find_and_restore(&cas_dir, "sz0001", &target, &out, norm, |s| s.to_string()).is_none()
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn fast_release_tiering_separates_cold_deps_and_hot_crates() {
    let base_dep = vec![
        "--crate-name".to_string(),
        "serde".to_string(),
        "--crate-type".to_string(),
        "rlib".to_string(),
        "--cap-lints".to_string(),
        "allow".to_string(),
        "-C".to_string(),
        "opt-level=3".to_string(),
        "-C".to_string(),
        "codegen-units=1".to_string(),
        "-C".to_string(),
        "lto=thin".to_string(),
    ];
    let mut final_dep = base_dep.clone();
    let mut key_dep = base_dep.clone();
    crate::wrapper::apply_fast_release_tiering(
        &mut final_dep,
        &mut key_dep,
        &base_dep,
        Some("/tmp/lto"),
        "",
        "s",
        false,
    );
    assert!(final_dep.contains(&"opt-level=s".to_string()));
    assert!(final_dep.contains(&"codegen-units=16".to_string()));
    assert!(final_dep.contains(&"embed-bitcode=no".to_string()));
    assert!(!final_dep.iter().any(|a| a.starts_with("lto=")));
    assert_eq!(final_dep, key_dep);

    // Hot override promotes dep crate back to ThinLTO.
    let mut final_hot_dep = base_dep.clone();
    let mut key_hot_dep = base_dep.clone();
    crate::wrapper::apply_fast_release_tiering(
        &mut final_hot_dep,
        &mut key_hot_dep,
        &base_dep,
        Some("/tmp/lto"),
        "serde",
        "s",
        false,
    );
    assert!(final_hot_dep.contains(&"opt-level=3".to_string()));
    assert!(final_hot_dep.contains(&"linker-plugin-lto".to_string()));
    assert!(final_hot_dep.contains(&"embed-bitcode=yes".to_string()));
    assert!(!final_hot_dep.iter().any(|a| a.starts_with("lto=")));

    // Workspace linking bin gets lld ThinLTO cache args in final_args, NOT in key_args.
    let base_bin = vec![
        "--crate-name".to_string(),
        "my_app".to_string(),
        "--crate-type".to_string(),
        "bin".to_string(),
        "--emit=dep-info,link".to_string(),
        "-C".to_string(),
        "opt-level=3".to_string(),
        "-C".to_string(),
        "lto=thin".to_string(),
    ];
    let mut final_bin = base_bin.clone();
    let mut key_bin = base_bin.clone();
    crate::wrapper::apply_fast_release_tiering(
        &mut final_bin,
        &mut key_bin,
        &base_bin,
        Some("/tmp/lto"),
        "",
        "s",
        true,
    );
    assert!(final_bin.contains(&"linker-plugin-lto".to_string()));
    assert!(!final_bin.iter().any(|a| a.starts_with("lto=")));
    assert!(
        final_bin
            .iter()
            .any(|a| a.contains("lldltocache:/tmp/lto") || a.contains("thinlto-cache-dir=/tmp/lto"))
    );
    assert!(
        !key_bin
            .iter()
            .any(|a| a.contains("lldltocache:") || a.contains("thinlto-cache-dir="))
    );
    assert!(
        key_bin
            .iter()
            .any(|a| a.contains("opt:lldlto=0") || a.contains("--lto-O0"))
    );
}

#[test]
fn cc_wrapper_recognizes_compilers_and_filters_flags() {
    assert!(crate::cc_wrapper::is_cc_compiler("cl.exe"));
    assert!(crate::cc_wrapper::is_cc_compiler(r"C:\MSVC\cl.exe"));
    assert!(crate::cc_wrapper::is_cc_compiler("gcc"));
    assert!(crate::cc_wrapper::is_cc_compiler("clang++"));
    assert!(crate::cc_wrapper::is_cc_compiler("x86_64-linux-gnu-gcc"));
    assert!(!crate::cc_wrapper::is_cc_compiler("rustc.exe"));
    assert!(!crate::cc_wrapper::is_cc_compiler("link.exe"));

    let root = temp_dir("cc-parse");
    let src = root.join("foo.c");
    fs::write(&src, "int foo(void) { return 42; }\n").unwrap();
    let s = src.to_string_lossy().to_string();

    // Valid MSVC /MD + /Z7 + /Fo: compile must cache cleanly (never confused with GNU -MD depfile flag).
    let ok_msvc = vec![
        "/nologo".to_string(),
        "/MD".to_string(),
        "/O2".to_string(),
        "/Z7".to_string(),
        "/c".to_string(),
        "/Fo:out.obj".to_string(),
        s.clone(),
    ];
    let parsed = crate::cc_wrapper::parse_cc_invocation("cl.exe", &ok_msvc).unwrap();
    assert_eq!(parsed.output, PathBuf::from("out.obj"));

    let ok_msvc_dash = vec![
        "-nologo".to_string(),
        "-MD".to_string(),
        "-O2".to_string(),
        "-Z7".to_string(),
        "-c".to_string(),
        "-Foout2.obj".to_string(),
        s.clone(),
    ];
    let parsed_dash = crate::cc_wrapper::parse_cc_invocation("cl.exe", &ok_msvc_dash).unwrap();
    assert_eq!(parsed_dash.output, PathBuf::from("out2.obj"));

    // Shared PDB `/Zi` and PCH `/Yc` must fail closed.
    let bad_zi = vec![
        "/Zi".to_string(),
        "/c".to_string(),
        "/Foout.obj".to_string(),
        s.clone(),
    ];
    assert!(crate::cc_wrapper::parse_cc_invocation("cl.exe", &bad_zi).is_none());
    let bad_pch = vec![
        "/Ycstdafx.h".to_string(),
        "/c".to_string(),
        "/Foout.obj".to_string(),
        s.clone(),
    ];
    assert!(crate::cc_wrapper::parse_cc_invocation("cl.exe", &bad_pch).is_none());

    // Valid GNU `-c -o` compile caches cleanly; `-MF` fails closed.
    let ok_gnu = vec![
        "-O2".to_string(),
        "-c".to_string(),
        "-o".to_string(),
        "foo.o".to_string(),
        s.clone(),
    ];
    let parsed_gnu = crate::cc_wrapper::parse_cc_invocation("gcc", &ok_gnu).unwrap();
    assert_eq!(parsed_gnu.output, PathBuf::from("foo.o"));
    let bad_mf = vec![
        "-MD".to_string(),
        "-MF".to_string(),
        "foo.d".to_string(),
        "-c".to_string(),
        "-o".to_string(),
        "foo.o".to_string(),
        s,
    ];
    assert!(crate::cc_wrapper::parse_cc_invocation("gcc", &bad_mf).is_none());

    let _ = fs::remove_dir_all(&root);
}
