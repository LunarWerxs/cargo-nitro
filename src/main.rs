mod cas;
mod cc_wrapper;
mod depfile;
mod hash;
mod launcher;
mod wrapper;

#[cfg(test)]
mod tests;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// When invoked as a Cargo subcommand (`cargo ferrojet build`), Cargo passes `"ferrojet"` as
/// `argv[1]`. Strip that leading token so both `cargo ferrojet build` and `cargo-ferrojet build`
/// work identically.
pub(crate) fn strip_cargo_subcommand_prefix(args: &[String]) -> &[String] {
    if args.first().map(|s| s.as_str()) == Some("ferrojet") {
        &args[1..]
    } else {
        args
    }
}

fn print_usage() {
    eprintln!(
        "cargo-ferrojet {VERSION} — drop-in Rust build accelerator (SHA-256 build cache + Cranelift dev mode)\n\
         Usage:\n\
           cargo ferrojet build [--stable] [--fast-cold] [--fast-release] [--lazy] [--cranelift] [--no-cc-cache] [--driver PATH] [--windows-trimmed PATH] [cargo args...]\n\
           cargo ferrojet test  [flags...] [cargo args...]\n\
           cargo ferrojet check [flags...] [cargo args...]\n\
           cargo ferrojet run   [flags...] [cargo args...]\n\
           cargo ferrojet clippy [cargo args...]\n\
           cargo ferrojet status\n\
           cargo ferrojet cache-prune [--dry-run]\n\
           cargo ferrojet cache-clear\n\
         As RUSTC_WRAPPER: cargo-ferrojet <rustc> <args...>\n\
         As CC wrapper:    cargo-ferrojet --cc-wrapper <compiler> <args...>"
    );
}

fn main() {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();
    let args = strip_cargo_subcommand_prefix(&raw_args);
    if args.is_empty() {
        print_usage();
        std::process::exit(2);
    }

    match args[0].as_str() {
        "--help" | "-h" | "help" => {
            print_usage();
            std::process::exit(0);
        }
        "--version" | "-V" => {
            println!("cargo-ferrojet {VERSION}");
            std::process::exit(0);
        }
        "--wrapper" => {
            std::process::exit(wrapper::run_wrapper(&args[1..]));
        }
        "--cc-wrapper" => {
            std::process::exit(cc_wrapper::run_cc_wrapper(&args[1..]));
        }
        _ => {}
    }

    // Auto-detect Cargo's RUSTC_WRAPPER / cc-rs cachepot shim invocation.
    let first_lower = std::path::Path::new(&args[0])
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if first_lower == "rustc" || first_lower == "rustc.exe" {
        std::process::exit(wrapper::run_wrapper(args));
    }
    if cc_wrapper::is_cc_compiler(&args[0]) {
        std::process::exit(cc_wrapper::run_cc_wrapper(args));
    }
    if first_lower == "clippy-driver"
        || first_lower == "clippy-driver.exe"
        || first_lower == "rustdoc"
        || first_lower == "rustdoc.exe"
        || first_lower == "miri"
        || first_lower == "miri.exe"
        || first_lower.ends_with("-driver")
        || first_lower.ends_with("-driver.exe")
    {
        let code = std::process::Command::new(&args[0])
            .args(&args[1..])
            .status()
            .map(|s| s.code().unwrap_or(1))
            .unwrap_or(1);
        std::process::exit(code);
    }

    std::process::exit(launcher::run_launcher(&args[0], &args[1..]));
}
