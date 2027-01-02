//! `cargo nitro doctor` — read-only, PII-scrubbed self-check report.
//!
//! Designed to be pasted directly into a GitHub issue: fixed-width columns using
//! `[ ok ]`, `[warn]`, `[FAIL]`, and `[    ]` tags, with strict redaction of home
//! paths, OS usernames, emails, tokens/secrets, and IP addresses.

use std::fmt::Write as _;
use std::process::Command;

use crate::cas;
use crate::launcher;

pub const REPO_URL: &str = "https://github.com/LunarWerxs/cargo-nitro";
pub const ISSUES_NEW_URL: &str = "https://github.com/LunarWerxs/cargo-nitro/issues/new";
pub const STUDIO_URL: &str = "https://lunarwerx.com/";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Ok,
    Warn,
    Fail,
    Info,
}

impl Status {
    fn tag(self) -> &'static str {
        match self {
            Status::Ok => "[ ok ]",
            Status::Warn => "[warn]",
            Status::Fail => "[FAIL]",
            Status::Info => "[    ]",
        }
    }
}

struct Report {
    out: String,
    problems: Vec<String>,
    warnings: usize,
}

impl Report {
    fn new() -> Self {
        Self {
            out: String::new(),
            problems: Vec::new(),
            warnings: 0,
        }
    }

    fn head(&mut self, title: &str) {
        let _ = write!(self.out, "\n{title}\n{}\n", "-".repeat(title.len()));
    }

    fn line(&mut self, status: Status, label: &str, detail: &str) {
        let _ = writeln!(self.out, "{} {label:<30} {detail}", status.tag());
        match status {
            Status::Fail => self.problems.push(format!("{label}: {detail}")),
            Status::Warn => self.warnings += 1,
            Status::Ok | Status::Info => {}
        }
    }

    fn write_verdict(&mut self) {
        self.head("Verdict");
        if self.problems.is_empty() {
            self.out.push_str("No blocking problem found.\n");
        } else {
            let _ = writeln!(
                self.out,
                "Problems found: {}. Follow the first fix, then run Doctor again.",
                self.problems.len()
            );
            for (i, problem) in self.problems.iter().enumerate() {
                let _ = writeln!(self.out, "  {}. {problem}", i + 1);
            }
        }
        if self.warnings > 0 {
            let _ = writeln!(
                self.out,
                "Warnings to review below: {}. Look for [warn].",
                self.warnings
            );
        }
    }
}

/// Entry point for `cargo nitro doctor`.
pub fn run_doctor() -> i32 {
    let (text, has_failures) = build_report();
    print!("{text}");
    if has_failures { 1 } else { 0 }
}

/// Build the full scrubbed doctor report. Returns `(report_text, has_failures)`.
pub fn build_report() -> (String, bool) {
    let mut r = Report::new();

    let _ = writeln!(
        r.out,
        "cargo-nitro {} — Doctor Report",
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(r.out, "Platform: {} / {}", std::env::consts::OS, std::env::consts::ARCH);

    r.head("Toolchain");
    match command_first_line("rustc", &["--version"]) {
        Some(ver) => r.line(Status::Ok, "rustc", &ver),
        None => r.line(Status::Fail, "rustc", "not found on PATH"),
    }
    match command_first_line("cargo", &["--version"]) {
        Some(ver) => r.line(Status::Ok, "cargo", &ver),
        None => r.line(Status::Fail, "cargo", "not found on PATH"),
    }
    match command_first_line("rustup", &["--version"]) {
        Some(ver) => r.line(Status::Ok, "rustup", &ver),
        None => r.line(Status::Warn, "rustup", "not found on PATH"),
    }
    match launcher::resolve_nightly_toolchain() {
        Some(tc) => r.line(Status::Ok, "nightly toolchain", &tc),
        None => r.line(
            Status::Info,
            "nightly toolchain",
            "not installed (optional; caching runs on stable Rust)",
        ),
    }

    r.head("Build Cache (CAS)");
    let cas_dir = cas::default_cas_dir(None);
    let cas_exists = cas_dir.is_dir();
    if cas_exists {
        r.line(Status::Ok, "cache directory", &cas_dir.display().to_string());
    } else if cas_dir.parent().is_some_and(|p| p.is_dir()) {
        r.line(
            Status::Info,
            "cache directory",
            &format!("{} (will be created on first build)", cas_dir.display()),
        );
    } else {
        r.line(
            Status::Warn,
            "cache directory",
            &format!("{} (parent folder does not exist yet)", cas_dir.display()),
        );
    }
    let st = cas::stats(&cas_dir);
    let cap = cas::max_cache_bytes();
    let cap_label = if cap == 0 {
        "unlimited".to_string()
    } else {
        format!("{:.2} GiB", cap as f64 / (1024.0 * 1024.0 * 1024.0))
    };
    r.line(
        Status::Info,
        "entries / size",
        &format!(
            "{} entries ({:.2} MiB) / cap {}",
            st.total_entries,
            st.total_bytes as f64 / (1024.0 * 1024.0),
            cap_label
        ),
    );
    r.line(
        Status::Info,
        "breakdown",
        &format!(
            "rlink={} ({:.2} MiB), cc={} ({:.2} MiB), thinlto={:.2} MiB",
            st.rlink_entries,
            st.rlink_bytes as f64 / (1024.0 * 1024.0),
            st.cc_entries,
            st.cc_bytes as f64 / (1024.0 * 1024.0),
            st.thinlto_bytes as f64 / (1024.0 * 1024.0),
        ),
    );

    r.head("Acceleration");
    match launcher::resolve_driver_path(None) {
        Some(p) => r.line(Status::Ok, "nitro-driver", &format!("{} (ready)", p.display())),
        None => r.line(
            Status::Info,
            "nitro-driver",
            "not installed (optional for 3x-5x cold dev builds)",
        ),
    }
    if cfg!(all(windows, target_env = "msvc")) && std::env::consts::ARCH == "x86_64" {
        match launcher::detect_windows_lld_link(None).or_else(|| launcher::find_on_path("wild.exe"))
        {
            Some(p) => r.line(Status::Ok, "fast linker", &p.display().to_string()),
            None => r.line(
                Status::Info,
                "fast linker",
                "lld-link.exe / wild.exe not found (using default link.exe)",
            ),
        }
    } else if launcher::find_on_path("mold").is_some() {
        r.line(Status::Ok, "fast linker", "mold");
    } else if launcher::find_on_path("lld").is_some() {
        r.line(Status::Ok, "fast linker", "lld");
    } else {
        r.line(Status::Info, "fast linker", "default system linker");
    }

    r.head("Environment");
    let wrapper_state = env_presence("RUSTC_WRAPPER");
    r.line(Status::Info, "RUSTC_WRAPPER", &wrapper_state);
    let max_gb_state = env_presence("CARGO_NITRO_MAX_GB");
    r.line(Status::Info, "CARGO_NITRO_MAX_GB", &max_gb_state);
    let linker_state = env_presence("CARGO_NITRO_LINKER");
    r.line(Status::Info, "CARGO_NITRO_LINKER", &linker_state);
    let cache_dir_state = env_presence("CARGO_NITRO_CACHE_DIR");
    r.line(Status::Info, "CARGO_NITRO_CACHE_DIR", &cache_dir_state);

    r.write_verdict();

    r.head("Support & Privacy");
    r.line(Status::Info, "Repository", REPO_URL);
    r.line(Status::Info, "Report issue / feedback", ISSUES_NEW_URL);
    r.line(Status::Info, "Studio", STUDIO_URL);
    r.out.push_str(
        "\nPrivacy: usernames, home paths, emails, tokens/secrets, and IP addresses\n\
         are scrubbed from this report before output.\n",
    );

    let has_failures = !r.problems.is_empty();
    let scrubbed = scrub_pii(&r.out);
    (scrubbed, has_failures)
}

fn command_first_line(bin: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(bin).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().next()?.trim();
    (!line.is_empty()).then(|| line.to_string())
}

fn env_presence(key: &str) -> String {
    match std::env::var(key) {
        Ok(v) if !v.trim().is_empty() => "set".to_string(),
        _ => "unset".to_string(),
    }
}

/// Scrub PII, credentials, paths containing usernames, emails, and IP addresses.
pub(crate) fn scrub_pii(input: &str) -> String {
    let mut s = input.to_string();

    // 1. Replace %USERPROFILE% / HOME values first so full paths are redacted consistently.
    for var in ["USERPROFILE", "HOME"] {
        if let Ok(val) = std::env::var(var) {
            let trimmed = val.trim().trim_end_matches(['\\', '/']);
            if trimmed.len() >= 3 {
                s = replace_ci(&s, trimmed, "<USER>");
                let fwd = trimmed.replace('\\', "/");
                if fwd != trimmed {
                    s = replace_ci(&s, &fwd, "<USER>");
                }
            }
        }
    }

    // 2. Replace literal `%USERPROFILE%` token if present.
    s = replace_ci(&s, "%USERPROFILE%", "<USER>");

    // 3. Replace Windows/Unix home directory username segments.
    s = scrub_home_segment(&s, r"C:\Users\", true);
    s = scrub_home_segment(&s, "C:/Users/", true);
    s = scrub_home_segment(&s, "/home/", false);
    s = scrub_home_segment(&s, "/Users/", false);

    // 4. Replace OS username from env vars.
    for var in ["USERNAME", "USER", "LOGNAME"] {
        if let Ok(name) = std::env::var(var) {
            let trimmed = name.trim();
            if trimmed.len() >= 3 {
                s = replace_word_ci(&s, trimmed, "<USER>");
            }
        }
    }

    // 5. Strip Authorization: Bearer <token> and common token prefixes.
    s = scrub_bearer_tokens(&s);
    s = scrub_query_secrets(&s);
    s = scrub_prefixed_tokens(&s);
    s = scrub_emails(&s);

    // 6. Strip IPv6 and IPv4 addresses.
    s = scrub_ipv6(&s);
    s = scrub_ipv4(&s);

    s
}

fn replace_ci(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_string();
    }
    let h_low = haystack.to_ascii_lowercase();
    let n_low = needle.to_ascii_lowercase();
    if h_low.len() != haystack.len() || n_low.len() != needle.len() {
        return haystack.replace(needle, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut start = 0;
    while let Some(rel) = h_low[start..].find(&n_low) {
        let pos = start + rel;
        out.push_str(&haystack[start..pos]);
        out.push_str(replacement);
        start = pos + needle.len();
    }
    out.push_str(&haystack[start..]);
    out
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn replace_word_ci(haystack: &str, word: &str, replacement: &str) -> String {
    if word.is_empty() {
        return haystack.to_string();
    }
    let h_bytes = haystack.as_bytes();
    let h_low = haystack.to_ascii_lowercase();
    let w_low = word.to_ascii_lowercase();
    if h_low.len() != haystack.len() || w_low.len() != word.len() {
        return haystack.replace(word, replacement);
    }
    let mut out = String::with_capacity(haystack.len());
    let mut start = 0;
    while let Some(rel) = h_low[start..].find(&w_low) {
        let pos = start + rel;
        let end = pos + word.len();
        let before_ok = pos == 0 || !is_ident_char(h_bytes[pos - 1]);
        let after_ok = end == h_bytes.len() || !is_ident_char(h_bytes[end]);
        out.push_str(&haystack[start..pos]);
        if before_ok && after_ok {
            out.push_str(replacement);
        } else {
            out.push_str(&haystack[pos..end]);
        }
        start = end;
    }
    out.push_str(&haystack[start..]);
    out
}

/// Scrub `<prefix><name>` -> `<prefix><USER>`.
fn scrub_home_segment(input: &str, prefix: &str, case_insensitive: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let p_len = prefix.len();
    let mut i = 0;
    while i < input.len() {
        let matches = if case_insensitive {
            input
                .get(i..i + p_len)
                .is_some_and(|sub| sub.eq_ignore_ascii_case(prefix))
        } else {
            input.get(i..i + p_len) == Some(prefix)
        };
        if matches {
            out.push_str(&input[i..i + p_len]);
            i += p_len;
            let seg_start = i;
            while i < input.len() {
                let b = input.as_bytes()[i];
                if b == b'\\' || b == b'/' || b.is_ascii_whitespace() || b == b'"' || b == b'\'' || b == b')' || b == b',' || b == b';' {
                    break;
                }
                i += 1;
            }
            let seg = &input[seg_start..i];
            if !seg.is_empty() && seg != "<USER>" {
                out.push_str("<USER>");
            } else {
                out.push_str(seg);
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_bearer_tokens(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let lower = input.to_ascii_lowercase();
    if lower.len() != input.len() {
        return input.to_string();
    }
    let needle = "bearer ";
    let mut i = 0;
    while let Some(rel) = lower[i..].find(needle) {
        let pos = i + rel;
        let tok_start = pos + needle.len();
        out.push_str(&input[i..tok_start]);
        let mut end = tok_start;
        while end < input.len() {
            let b = input.as_bytes()[end];
            if b.is_ascii_whitespace() || matches!(b, b'"' | b'\'' | b',' | b';' | b')' | b'>') {
                break;
            }
            end += 1;
        }
        if end > tok_start {
            out.push_str("<REDACTED>");
        }
        i = end;
    }
    out.push_str(&input[i..]);
    out
}

fn scrub_query_secrets(input: &str) -> String {
    const KEYS: &[&str] = &[
        "api_key=",
        "apikey=",
        "passkey=",
        "password=",
        "secret=",
        "token=",
        "cookie=",
        "set-cookie:",
        "auth=",
        "key=",
    ];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let matched = KEYS.iter().find(|k| {
            let klen = k.len();
            if i + klen > bytes.len() {
                return false;
            }
            if !input
                .get(i..i + klen)
                .is_some_and(|sub| sub.eq_ignore_ascii_case(k))
            {
                return false;
            }
            // Ensure key is at a boundary so `primary_key=` or `monkey=` doesn't false-match `key=`.
            i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_'
        });
        if let Some(k) = matched {
            out.push_str(&input[i..i + k.len()]);
            i += k.len();
            // Skip single leading space after `Set-Cookie:`
            if k.ends_with(':') && i < bytes.len() && bytes[i] == b' ' {
                out.push(' ');
                i += 1;
            }
            let val_start = i;
            let stop_at_semi = !k.eq_ignore_ascii_case("cookie=") && !k.eq_ignore_ascii_case("set-cookie:");
            while i < bytes.len() {
                let b = bytes[i];
                if b == b'&'
                    || b == b'\r'
                    || b == b'\n'
                    || b == b'"'
                    || b == b'\''
                    || b == b')'
                    || (stop_at_semi && (b.is_ascii_whitespace() || b == b';'))
                {
                    break;
                }
                i += 1;
            }
            if i > val_start {
                out.push_str("<REDACTED>");
            }
        } else {
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

fn scrub_prefixed_tokens(input: &str) -> String {
    const PREFIXES: &[&str] = &["github_pat_", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "sk-"];
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let matched = PREFIXES.iter().find(|p| {
            let plen = p.len();
            i + plen < bytes.len()
                && input
                    .get(i..i + plen)
                    .is_some_and(|sub| sub.eq_ignore_ascii_case(p))
                && (i == 0 || !is_ident_char(bytes[i - 1]))
        });
        if let Some(p) = matched {
            let mut end = i + p.len();
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            let tok_len = end - (i + p.len());
            if tok_len >= 8 {
                out.push_str("<REDACTED>");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn scrub_emails(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(at_rel) = input[i..].find('@') {
            let at = i + at_rel;
            let mut local_start = at;
            while local_start > i
                && matches!(
                    bytes[local_start - 1],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'_' | b'%' | b'+' | b'-'
                )
            {
                local_start -= 1;
            }
            let mut dom_end = at + 1;
            while dom_end < bytes.len()
                && matches!(
                    bytes[dom_end],
                    b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-'
                )
            {
                dom_end += 1;
            }
            // Trim trailing punctuation dots.
            while dom_end > at + 1 && bytes[dom_end - 1] == b'.' {
                dom_end -= 1;
            }
            let local = &input[local_start..at];
            let domain = &input[at + 1..dom_end];
            let valid_domain = domain.contains('.')
                && !domain.starts_with('.')
                && domain.rsplit('.').next().is_some_and(|tld| tld.len() >= 2 && tld.bytes().all(|b| b.is_ascii_alphabetic()));
            if !local.is_empty() && valid_domain {
                out.push_str(&input[i..local_start]);
                out.push_str("<EMAIL>");
                i = dom_end;
                continue;
            }
            out.push_str(&input[i..=at]);
            i = at + 1;
        } else {
            out.push_str(&input[i..]);
            break;
        }
    }
    out
}

fn scrub_ipv4(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit()
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'.')
            && let Some(end) = match_ipv4(&bytes[i..])
        {
            out.push_str("<IP>");
            i += end;
            continue;
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn match_ipv4(slice: &[u8]) -> Option<usize> {
    let mut idx = 0;
    for octet_idx in 0..4 {
        let start = idx;
        let mut val: u32 = 0;
        while idx < slice.len() && slice[idx].is_ascii_digit() {
            val = val * 10 + (slice[idx] - b'0') as u32;
            idx += 1;
            if idx - start > 3 {
                return None;
            }
        }
        if idx == start || val > 255 {
            return None;
        }
        if octet_idx < 3 {
            if idx >= slice.len() || slice[idx] != b'.' {
                return None;
            }
            idx += 1;
        }
    }
    if idx < slice.len() && (slice[idx].is_ascii_alphanumeric() || slice[idx] == b'.') {
        return None;
    }
    Some(idx)
}

fn scrub_ipv6(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if (bytes[i].is_ascii_hexdigit() || bytes[i] == b':')
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
        {
            let mut end = i;
            let mut colons = 0usize;
            while end < bytes.len() && (bytes[end].is_ascii_hexdigit() || bytes[end] == b':') {
                if bytes[end] == b':' {
                    colons += 1;
                }
                end += 1;
            }
            // Trim trailing single colon (e.g. `foo:`).
            while end > i && bytes[end - 1] == b':' && !(end - i >= 2 && bytes[end - 2] == b':') {
                end -= 1;
                colons -= 1;
            }
            let cand = &input[i..end];
            if colons >= 2 && is_valid_ipv6(cand) {
                out.push_str("<IP>");
                i = end;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_valid_ipv6(s: &str) -> bool {
    if s.contains(":::") {
        return false;
    }
    let has_double = s.contains("::");
    let parts: Vec<&str> = s.split(':').collect();
    if has_double {
        if s.matches("::").count() > 1 {
            return false;
        }
        let non_empty = parts.iter().filter(|p| !p.is_empty()).count();
        if non_empty > 7 {
            return false;
        }
        parts
            .iter()
            .filter(|p| !p.is_empty())
            .all(|p| p.len() <= 4 && p.bytes().all(|b| b.is_ascii_hexdigit()))
    } else {
        parts.len() == 8
            && parts
                .iter()
                .all(|p| !p.is_empty() && p.len() <= 4 && p.bytes().all(|b| b.is_ascii_hexdigit()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_uses_expected_tags_and_links() {
        let (report, _has_failures) = build_report();
        assert!(report.contains("cargo-nitro "));
        assert!(report.contains("Doctor Report"));
        assert!(report.contains("Verdict"));
        assert!(
            report.contains("[ ok ]") || report.contains("[warn]") || report.contains("[FAIL]"),
            "report should contain status tags:\n{report}"
        );
        assert!(report.contains("[    ]"));
        assert!(report.contains(REPO_URL));
        assert!(report.contains(ISSUES_NEW_URL));
        assert!(report.contains(STUDIO_URL));
    }

    #[test]
    fn scrubs_home_paths_and_userprofile() {
        let raw = r"Path C:\Users\Alice\AppData\Local\cargo-nitro and C:/Users/Bob/.cargo and /home/carol/proj and /Users/dave/src and %USERPROFILE%\bin";
        let scrubbed = scrub_pii(raw);
        for name in ["Alice", "Bob", "carol", "dave"] {
            assert!(!scrubbed.contains(name), "leaked {name} in: {scrubbed}");
        }
        assert!(
            !scrubbed.to_ascii_lowercase().contains("%userprofile%"),
            "leaked %USERPROFILE% in: {scrubbed}"
        );
        assert!(scrubbed.contains("<USER>"));
    }

    #[test]
    fn scrubs_emails() {
        let raw = "Contact alice.smith+test@example.org or bob@company.co.uk for details.";
        let scrubbed = scrub_pii(raw);
        assert!(!scrubbed.contains("alice.smith"));
        assert!(!scrubbed.contains("example.org"));
        assert!(!scrubbed.contains("bob@company.co.uk"));
        assert_eq!(scrubbed, "Contact <EMAIL> or <EMAIL> for details.");
    }

    #[test]
    fn scrubs_tokens_passwords_cookies_and_query_params() {
        let raw = "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.secret\n\
                   token=abc123def&key=mysecretkey&passkey=998877&secret=shh&password=hunter2\n\
                   GH=ghp_1234567890abcdefghijklmnopqrstuv\n\
                   API=sk-1234567890abcdef\n\
                   Set-Cookie: session=xyz; HttpOnly";
        let scrubbed = scrub_pii(raw);
        for leaked in [
            "eyJhbGciOiJIUzI1NiJ9",
            "abc123def",
            "mysecretkey",
            "998877",
            "shh",
            "hunter2",
            "ghp_1234567890",
            "sk-1234567890",
            "session=xyz",
        ] {
            assert!(!scrubbed.contains(leaked), "leaked {leaked} in: {scrubbed}");
        }
        assert!(scrubbed.contains("<REDACTED>"));
    }

    #[test]
    fn scrubs_ipv4_and_ipv6_but_preserves_versions() {
        let raw = "cargo-nitro 0.3.1 rustc 1.85.0 server 192.168.1.42 peer 10.0.0.1 v6 2001:0db8:85a3:0000:0000:8a2e:0370:7334 lo ::1";
        let scrubbed = scrub_pii(raw);
        assert!(scrubbed.contains("0.3.1"), "version stripped: {scrubbed}");
        assert!(scrubbed.contains("1.85.0"), "version stripped: {scrubbed}");
        assert!(!scrubbed.contains("192.168.1.42"), "IPv4 leaked: {scrubbed}");
        assert!(!scrubbed.contains("10.0.0.1"), "IPv4 leaked: {scrubbed}");
        assert!(!scrubbed.contains("2001:0db8"), "IPv6 leaked: {scrubbed}");
        assert!(!scrubbed.contains("::1"), "IPv6 loopback leaked: {scrubbed}");
        assert!(scrubbed.contains("<IP>"));
    }

    #[test]
    fn verdict_counts_failures_and_warnings() {
        let mut r = Report::new();
        r.line(Status::Ok, "rustc", "rustc 1.85.0");
        r.line(Status::Warn, "rustup", "not found");
        r.line(Status::Fail, "cargo", "not found");
        r.write_verdict();
        assert!(r.out.contains("Problems found: 1."));
        assert!(r.out.contains("Warnings to review below: 1."));
        assert!(r.out.contains("[ ok ]"));
        assert!(r.out.contains("[warn]"));
        assert!(r.out.contains("[FAIL]"));
    }
}
