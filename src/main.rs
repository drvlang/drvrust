mod build;
mod linker;
mod nixstore;
mod plan;
mod sha256;
mod tar_gz;
mod toml;
mod unit;

use std::{env, fs, os::unix::fs::symlink, path::Path, process};

fn run() -> Result<(), String> {
    let args: Vec<String> = env::args().collect();
    if let Some(arg0) = args.first() {
        let base = Path::new(arg0)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        match base {
            "drvrust-ld" => return linker::run(&args[1..]),
            "drvrust-rustc" => return unit::rustc(&args[1..]),
            "drvrust-rustc-wrapper" => return linker::run_rustc_wrapper(&args[1..]),
            "drvrust-cc" => return linker::run_cc(&args[1..]),
            _ => {}
        }
        if base.starts_with("build-script-") {
            return unit::build_script(arg0);
        }
    }
    let Some(cmd) = args.get(1).map(String::as_str) else {
        return Err("usage: drvrust-worker <internal-plan|internal-symlink|internal-mkdir|build-crate|vendor-crates|build-cargo|internal-unit>".into());
    };
    if cmd == "rustc" || cmd.ends_with("/rustc") {
        return unit::rustc(&args[1..]);
    }
    match cmd {
        "internal-plan" => plan::internal_plan(),
        "internal-symlink" => {
            let target = args.get(2).ok_or("internal-symlink: missing target")?;
            let out = args.get(3).ok_or("internal-symlink: missing out")?;
            symlink(target, out).map_err(|e| format!("symlinking {out} -> {target}: {e}"))
        }
        "internal-mkdir" => {
            let out = args.get(2).ok_or("internal-mkdir: missing out")?;
            fs::create_dir_all(out).map_err(|e| format!("mkdir {out}: {e}"))
        }
        "build-crate" => build::build_crate(),
        "vendor-crates" => build::vendor_crates(),
        "build-cargo" => build::build_cargo(),
        "internal-unit" => unit::internal(&args[2..]),
        other => Err(format!("unknown drvrust-worker command: {other}")),
    }
}

fn main() {
    if let Err(err) = run() {
        eprintln!("drvrust-worker error: {err}");
        process::exit(1);
    }
}
