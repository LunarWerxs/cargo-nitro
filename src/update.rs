//! `cargo nitro update` and `cargo nitro auto-update`: installs the latest GitHub release.
//!
//! A build starts this program once per crate, so the file must never be missing, not even for a
//! moment: moving the running program aside makes other builds fail. The new file is therefore
//! renamed *over* the old one in a single step. Windows allows that only while no copy is
//! running, so a helper copy of this program waits for such a moment.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::hash;

const REPO_URL: &str = "https://github.com/LunarWerxs/cargo-nitro";
const MAX_DOWNLOAD_BYTES: &str = "104857600";
const STAGE_DIR: &str = ".cargo-nitro-update";
const PREVIOUS_SUFFIX: &str = "previous";
/// Builds can keep the program busy for long; after this the next daily run tries again.
const APPLY_PATIENCE: Duration = Duration::from_secs(4 * 60 * 60);
const APPLY_RETRY: Duration = Duration::from_millis(200);

pub fn run_update(args: &[String]) -> i32 {
    let quiet = args.iter().any(|a| a == "--quiet");
    match update(args.iter().any(|a| a == "--check")) {
        Ok(msg) => {
            if !quiet {
                println!("cargo-nitro: {msg}");
            }
            0
        }
        Err(e) => {
            eprintln!("cargo-nitro: update failed: {e}");
            1
        }
    }
}

fn update(check_only: bool) -> Result<String, String> {
    let current = env!("CARGO_PKG_VERSION");
    let latest = latest_version()?;
    if parse_version(&latest) <= parse_version(current) {
        return Ok(format!("{current} is up to date"));
    }
    if check_only {
        return Ok(format!("{latest} is available (this is {current})"));
    }

    let live = live_exe()?;
    let dir = live.parent().ok_or("this program has no folder")?;
    let stage = dir.join(STAGE_DIR);
    fs::create_dir_all(&stage).map_err(|e| format!("{}: {e}", stage.display()))?;
    let lock = open_lock(&stage)?;
    if lock.try_lock().is_err() {
        return Ok("another update is already under way".to_string());
    }

    let (target, ext) = platform().ok_or("there is no prebuilt release for this platform")?;
    let package = format!("cargo-nitro-v{latest}-{target}");
    let archive_name = format!("{package}.{ext}");
    let archive = stage.join(&archive_name);
    let release = format!("{}/releases/download/v{latest}", repo_url());
    let sums = stage.join("SHA256SUMS.txt");
    download(&format!("{release}/SHA256SUMS.txt"), &sums)?;
    download(&format!("{release}/{archive_name}"), &archive)?;
    let sums_text = fs::read_to_string(&sums).map_err(|e| e.to_string())?;
    let expected = expected_digest(&sums_text, &archive_name)
        .ok_or_else(|| format!("{archive_name} has no checksum"))?;
    let (actual, _) = hash::hash_file_hex(&archive).map_err(|e| e.to_string())?;
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(format!("{archive_name} does not match its checksum"));
    }

    let unpacked = stage.join(&package);
    let _ = fs::remove_dir_all(&unpacked);
    run(Command::new(system_tool("tar"))
        .arg("-xf")
        .arg(&archive_name)
        .current_dir(&stage))?;
    let fresh = unpacked.join(exe_name("cargo-nitro"));
    let answer = run(Command::new(&fresh).arg("--version"))?;
    if answer.trim() != format!("cargo-nitro {latest}") {
        return Err(format!("the new program calls itself {:?}", answer.trim()));
    }

    let mut swaps = vec![(fresh, live.clone())];
    // `nitro-driver` is optional: replace it only where it is installed.
    let driver = exe_name("nitro-driver");
    if dir.join(&driver).is_file() && unpacked.join(&driver).is_file() {
        swaps.push((unpacked.join(&driver), dir.join(&driver)));
    }
    let _ = fs::remove_file(&archive);
    drop(lock);

    if swaps.iter().all(|(new, old)| swap(new, old).is_ok()) {
        return Ok(format!("updated {current} to {latest}"));
    }
    let helper = stage.join(exe_name("apply"));
    fs::copy(&live, &helper).map_err(|e| format!("{}: {e}", helper.display()))?;
    let mut cmd = Command::new(&helper);
    cmd.arg("--apply-update");
    for (new, old) in &swaps {
        cmd.arg(new).arg(old);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    no_window(&mut cmd);
    keep_own_output_private();
    cmd.spawn().map_err(|e| e.to_string())?;
    Ok(format!(
        "{latest} is ready and takes over as soon as no build is running"
    ))
}

/// Helper process: `--apply-update <new> <old> [<new> <old>]`.
pub fn run_apply(args: &[String]) -> i32 {
    let Ok(me) = std::env::current_exe() else {
        return 1;
    };
    let Some(stage) = me.parent() else { return 1 };
    let Ok(lock) = open_lock(stage) else { return 1 };
    if lock.try_lock().is_err() {
        return 0;
    }
    let mut left: Vec<(&Path, &Path)> = args
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[new, old]| (Path::new(new), Path::new(old)))
        .collect();
    let start = Instant::now();
    loop {
        left.retain(|(new, old)| swap(new, old).is_err());
        if left.is_empty() {
            return 0;
        }
        if start.elapsed() > APPLY_PATIENCE {
            return 1;
        }
        std::thread::sleep(APPLY_RETRY);
    }
}

/// Put `new` in the place of `old` in one step and keep a copy of `old` beside it. Fails without
/// changing `old` while that is in use.
fn swap(new: &Path, old: &Path) -> io::Result<()> {
    if new.is_file() {
        // Same folder, same volume: the rename below is then a single step.
        let ready = sibling(old, "new");
        fs::copy(new, &ready)?;
        let previous = sibling(old, PREVIOUS_SUFFIX);
        fs::copy(old, &previous)?;
        fs::rename(&ready, old).inspect_err(|_| {
            let _ = fs::remove_file(&ready);
        })?;
        let _ = fs::remove_file(new);
    }
    Ok(())
}

/// `cargo-nitro.exe` -> `cargo-nitro.<tag>.exe`
fn sibling(exe: &Path, tag: &str) -> PathBuf {
    let stem = exe.file_stem().unwrap_or_default().to_string_lossy();
    exe.with_file_name(exe_name(&format!("{stem}.{tag}")))
}

fn exe_name(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::EXE_SUFFIX)
}

fn live_exe() -> Result<PathBuf, String> {
    std::env::current_exe()
        .and_then(|p| if cfg!(unix) { p.canonicalize() } else { Ok(p) })
        .map_err(|e| format!("cannot locate this program: {e}"))
}

fn open_lock(stage: &Path) -> Result<fs::File, String> {
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(stage.join(".lock"))
        .map_err(|e| e.to_string())
}

fn platform() -> Option<(&'static str, &'static str)> {
    if cfg!(all(windows, target_arch = "x86_64")) {
        Some(("x86_64-pc-windows-msvc", "zip"))
    } else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        Some(("x86_64-unknown-linux-gnu", "tar.gz"))
    } else {
        None
    }
}

/// Debug builds (the tests) may fetch from a local server instead.
fn repo_url() -> String {
    if cfg!(debug_assertions)
        && let Ok(url) = std::env::var("CARGO_NITRO_TEST_REPO_URL")
    {
        return url;
    }
    REPO_URL.to_string()
}

fn parse_version(v: &str) -> Option<[u64; 3]> {
    let mut parts = v.split('.').map(|p| p.parse::<u64>().ok());
    let version = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(version)
}

/// GitHub redirects `/releases/latest` to the page of the newest full release.
fn latest_version() -> Result<String, String> {
    let url = format!("{}/releases/latest", repo_url());
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let target = run(curl()
        .args(["--max-time", "30", "-o", null, "-w", "%{redirect_url}"])
        .arg(&url))?;
    let version = target.trim().rsplit_once("/tag/v").map(|(_, v)| v);
    version
        .filter(|v| parse_version(v).is_some())
        .map(str::to_string)
        .ok_or_else(|| format!("no release found at {url}"))
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    run(curl()
        .args(["-L", "--max-time", "600"])
        .args(["--max-filesize", MAX_DOWNLOAD_BYTES, "-o"])
        .arg(to)
        .arg(url))
    .map(drop)
}

fn curl() -> Command {
    let mut cmd = Command::new(system_tool("curl"));
    let proto = if repo_url() == REPO_URL {
        "=https"
    } else {
        "=http,https"
    };
    cmd.args(["-q", "-fsS", "--proto", proto, "--proto-redir", proto])
        .args(["--connect-timeout", "15", "-A", "cargo-nitro-update"]);
    cmd
}

/// Windows ships curl and tar; take exactly those and not whatever comes first on `PATH`.
fn system_tool(name: &str) -> PathBuf {
    if cfg!(windows)
        && let Some(root) = std::env::var_os("SystemRoot")
    {
        return Path::new(&root).join("System32").join(exe_name(name));
    }
    PathBuf::from(name)
}

fn expected_digest<'a>(sums: &'a str, file: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (digest, name) = line.split_once(char::is_whitespace)?;
        (name.trim_start().trim_start_matches('*') == file && digest.len() == 64).then_some(digest)
    })
}

fn run(cmd: &mut Command) -> Result<String, String> {
    no_window(cmd);
    let name = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{name}: {e}"))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let detail = String::from_utf8_lossy(&out.stderr).trim().to_string();
    Err(format!("{name}: {} {detail}", out.status))
}

/// A child on Windows inherits our output pipes even when it does not use them. Whoever reads
/// them would then wait for the helper as well, which can take hours.
fn keep_own_output_private() {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        const HANDLE_FLAG_INHERIT: u32 = 1;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
        }
        for handle in [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ] {
            // SAFETY: changes one flag of a handle this process owns; an invalid one is refused.
            unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}

#[cfg_attr(not(windows), allow(unused_variables))]
fn no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
}

pub fn run_auto_update(args: &[String]) -> i32 {
    let done = match args.first().map(String::as_str) {
        Some("on") => live_exe().and_then(|exe| schedule::on(&exe)),
        Some("off") => schedule::off(),
        Some("status") | None => schedule::status(),
        Some(other) => Err(format!("unknown option '{other}' (expected on|off|status)")),
    };
    match done {
        Ok(msg) => {
            println!("cargo-nitro: {msg}");
            0
        }
        Err(e) => {
            eprintln!("cargo-nitro: {e}");
            1
        }
    }
}

#[cfg(windows)]
mod schedule {
    use super::*;

    const TASK: &str = "Cargo Nitro update";

    fn schtasks(args: &[&str]) -> Result<String, String> {
        run(Command::new(system_tool("schtasks")).args(args))
    }

    fn escaped(text: &str) -> String {
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('"', "&quot;")
    }

    /// Runs as the signed-in user with ordinary rights. `conhost --headless` keeps the console
    /// window of a command line program from flashing up.
    pub(super) fn task_xml(exe: &str) -> String {
        format!(
            r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo><Description>Keeps cargo-nitro up to date.</Description></RegistrationInfo>
  <Triggers><CalendarTrigger>
    <StartBoundary>2026-01-01T12:00:00</StartBoundary><Enabled>true</Enabled>
    <RandomDelay>PT4H</RandomDelay>
    <ScheduleByDay><DaysInterval>1</DaysInterval></ScheduleByDay>
  </CalendarTrigger></Triggers>
  <Principals><Principal id="Author">
    <LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel>
  </Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>true</RunOnlyIfNetworkAvailable>
    <ExecutionTimeLimit>PT6H</ExecutionTimeLimit>
    <Enabled>true</Enabled>
  </Settings>
  <Actions Context="Author"><Exec>
    <Command>%SystemRoot%\System32\conhost.exe</Command>
    <Arguments>--headless {} update --quiet</Arguments>
  </Exec></Actions>
</Task>
"#,
            escaped(&format!("\"{exe}\""))
        )
    }

    pub(super) fn on(exe: &Path) -> Result<String, String> {
        let bytes: Vec<u8> = std::iter::once(0xFEFF)
            .chain(task_xml(&exe.to_string_lossy()).encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        let file = exe.with_extension(format!("{}.task.xml", std::process::id()));
        fs::write(&file, bytes).map_err(|e| format!("{}: {e}", file.display()))?;
        let name = file.to_string_lossy();
        let done = schtasks(&["/Create", "/F", "/TN", TASK, "/XML", &name]);
        let _ = fs::remove_file(&file);
        done.map(|_| "looks for a new version once a day from now on".to_string())
    }

    pub(super) fn off() -> Result<String, String> {
        if schtasks(&["/Query", "/TN", TASK]).is_ok() {
            schtasks(&["/Delete", "/F", "/TN", TASK])?;
        }
        Ok("automatic updates are off".to_string())
    }

    pub(super) fn status() -> Result<String, String> {
        let on = schtasks(&["/Query", "/TN", TASK]).is_ok();
        Ok(format!(
            "automatic updates are {}",
            if on { "on" } else { "off" }
        ))
    }
}

#[cfg(not(windows))]
mod schedule {
    use super::*;

    const HINT: &str = "automatic updates are set up by Cargo Nitro on Windows only; elsewhere \
                        let cron run `cargo-nitro update --quiet` once a day";

    pub(super) fn on(_: &Path) -> Result<String, String> {
        Err(HINT.to_string())
    }

    pub(super) fn off() -> Result<String, String> {
        Ok(HINT.to_string())
    }

    pub(super) fn status() -> Result<String, String> {
        Ok(HINT.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_as_numbers() {
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
        assert!(parse_version("1.0.0") > parse_version("0.99.99"));
        for bad in ["", "1.2", "1.2.3.4", "1.2.x", "../1.2.3", "1.2.3-rc1"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    #[test]
    fn checksum_is_taken_from_the_line_of_that_very_file() {
        let d = "a".repeat(64);
        let sums = format!("{}  other.zip\n{d} *x.zip\nshort  y.zip\n", "b".repeat(64));
        assert_eq!(expected_digest(&sums, "x.zip"), Some(d.as_str()));
        assert_eq!(expected_digest(&sums, "y.zip"), None);
        assert_eq!(expected_digest(&sums, "z.zip"), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_path_cannot_break_out_of_the_task() {
        let xml = schedule::task_xml(r"C:\A & B\cargo-nitro.exe");
        assert!(xml.contains("--headless &quot;C:\\A &amp; B\\cargo-nitro.exe&quot; update"));
    }
}
