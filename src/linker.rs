//! Minimal GNU ld wrapper invoked by `rustc -C linker=.../drvrust-ld`.
//! Eliminates `gcc-15.3.0` (264 MiB NAR / 98.6 MiB compressed) from pure-Rust links.

use std::{
    collections::BTreeSet,
    env,
    ffi::OsStr,
    fs,
    io::{self, Read, Write},
    os::{fd::FromRawFd, unix::process::CommandExt},
    path::{Path, PathBuf},
    process::{self, Command},
};

unsafe extern "C" {
    fn nice(inc: i32) -> i32;
}

pub fn run(raw_args: &[String]) -> Result<(), String> {
    let ld = env::var("DRVRUST_LD").map_err(|_| "DRVRUST_LD not set")?;
    let glibc = env::var("DRVRUST_GLIBC").map_err(|_| "DRVRUST_GLIBC not set")?;
    let gcc_lib = env::var("DRVRUST_GCC_LIB").map_err(|_| "DRVRUST_GCC_LIB not set")?;
    let crt = env::var("DRVRUST_CRT").map_err(|_| "DRVRUST_CRT not set")?;
    let arch = env::var("DRVRUST_ARCH").unwrap_or_else(|_| env::consts::ARCH.into());

    let (emulation, dyn_linker) = match arch.as_str() {
        "x86_64" => ("elf_x86_64", format!("{glibc}/lib/ld-linux-x86-64.so.2")),
        "aarch64" => ("aarch64linux", format!("{glibc}/lib/ld-linux-aarch64.so.1")),
        other => return Err(format!("unsupported linker arch: {other}")),
    };

    let mut is_shared = false;
    let mut is_static = false;
    let mut translated: Vec<String> = Vec::with_capacity(raw_args.len() + 16);

    let mut i = 0;
    while i < raw_args.len() {
        let a = &raw_args[i];
        i += 1;
        if a == "-shared" {
            is_shared = true;
            continue;
        }
        if a == "-static" {
            is_static = true;
            continue;
        }
        if let Some(rest) = a.strip_prefix("-Wl,") {
            for part in rest.split(',') {
                if !part.is_empty() {
                    translated.push(part.to_owned());
                }
            }
            continue;
        }
        // Ignore GCC-driver-only flags emitted by rustc.
        if matches!(
            a.as_str(),
            "-m64" | "-nodefaultlibs" | "-nostartfiles" | "-pie" | "-no-pie" | "-Wl"
        ) || a.starts_with("-B")
            || a.starts_with("-fuse-ld=")
            || a.starts_with("-m")
        {
            continue;
        }
        translated.push(a.clone());
    }

    let mut cmd = Command::new(&ld);
    cmd.args(["--eh-frame-hdr", "--build-id", "-m", emulation]);
    if is_shared {
        cmd.arg("-shared");
    } else if is_static {
        cmd.arg("-static");
    } else {
        cmd.arg("-pie");
        cmd.args(["-dynamic-linker", &dyn_linker]);
    }
    if !is_static {
        cmd.args(["-rpath", &format!("{glibc}/lib:{gcc_lib}/lib")]);
    }
    if !is_shared {
        cmd.arg(if is_static {
            format!("{glibc}/lib/crt1.o")
        } else {
            format!("{glibc}/lib/Scrt1.o")
        });
    }
    cmd.arg(format!("{glibc}/lib/crti.o"));
    cmd.arg(if is_static {
        format!("{crt}/crtbeginT.o")
    } else {
        format!("{crt}/crtbeginS.o")
    });

    cmd.args(&translated);

    cmd.arg(format!("-L{glibc}/lib"));
    cmd.arg(format!("-L{gcc_lib}/lib"));
    cmd.arg(format!("-L{crt}"));
    if is_static {
        cmd.args(["--start-group", "-lgcc", "-lgcc_eh", "-lc", "--end-group"]);
    } else {
        cmd.args(["-lgcc_s", "-lc", "-lgcc"]);
    }
    cmd.arg(if is_static {
        format!("{crt}/crtend.o")
    } else {
        format!("{crt}/crtendS.o")
    });
    cmd.arg(format!("{glibc}/lib/crtn.o"));

    let status = cmd
        .status()
        .map_err(|e| format!("invoking {ld}: {e}"))?;
    if !status.success() {
        return Err(format!("linker {ld} failed with {status}"));
    }
    Ok(())
}

/// Downgrades test-only `rustc` invocations (`--test` or test-phase dev-deps)
/// to `opt-level=0`, disabling LTO and bitcode embedding while leaving shipped
/// release binaries and production dependencies at full release optimization.
fn rewrite_test_rustc_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len() + 2);
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "-C" && i + 1 < args.len() {
            let v = &args[i + 1];
            if v.starts_with("opt-level=") {
                out.push("-C".into());
                out.push("opt-level=0".into());
                i += 2;
                continue;
            }
            if v == "lto" || v.starts_with("lto=") || v.starts_with("embed-bitcode=") {
                i += 2;
                continue;
            }
        } else if a.starts_with("-Copt-level=") {
            out.push("-Copt-level=0".into());
            i += 1;
            continue;
        } else if a == "-Clto" || a.starts_with("-Clto=") || a.starts_with("-Cembed-bitcode=") {
            i += 1;
            continue;
        }
        out.push(a.clone());
        i += 1;
    }
    out.push("-C".into());
    out.push("embed-bitcode=no".into());
    out
}

pub fn is_optimized_rustc(args: &[String]) -> bool {
    let mut optimized = false;
    let mut i = 0;
    while i < args.len() {
        let opt = if args[i] == "-C" && i + 1 < args.len() {
            let v = args[i + 1].strip_prefix("opt-level=");
            i += 2;
            v
        } else {
            let v = args[i].strip_prefix("-Copt-level=");
            i += 1;
            v
        };
        if let Some(level) = opt {
            optimized = level != "0";
        }
    }
    optimized
}

pub fn run_rustc_wrapper(raw_args: &[String]) -> Result<(), String> {
    let (rustc, rustc_args) = raw_args
        .split_first()
        .ok_or("drvrust-rustc-wrapper: missing rustc path")?;

    let has_crate = rustc_args.iter().any(|a| a == "--crate-name");
    let is_test = has_crate
        && (rustc_args.iter().any(|a| a == "--test")
            || env::var_os("DRVRUST_FAST_TEST").as_deref() == Some(OsStr::new("1")));

    let is_build_script = rustc_args
        .windows(2)
        .any(|w| w[0] == "--crate-name" && w[1].starts_with("build_script_"));
    let is_bin = rustc_args
        .windows(2)
        .any(|w| w[0] == "--crate-type" && w[1] == "bin")
        || rustc_args.iter().any(|a| a == "--crate-type=bin");
    let is_proc_macro = rustc_args
        .windows(2)
        .any(|w| w[0] == "--crate-type" && w[1] == "proc-macro")
        || rustc_args.iter().any(|a| a == "--crate-type=proc-macro");

    if has_crate
        && !is_build_script
        && !is_bin
        && env::var_os("DRVRUST_NICE_RUSTC").as_deref() == Some(OsStr::new("1"))
        && (is_optimized_rustc(rustc_args) || is_proc_macro || is_test)
    {
        unsafe {
            nice(19);
        }
    }

    let mut cmd = Command::new(rustc);
    if is_test {
        cmd.args(rewrite_test_rustc_args(rustc_args));
    } else {
        cmd.args(rustc_args);
    }
    let err = cmd.exec();
    Err(format!("exec {rustc}: {err}"))
}

fn push_flag_file(out: &mut Vec<String>, path: &Path) {
    if let Ok(text) = fs::read_to_string(path) {
        for tok in text.split_whitespace() {
            out.push(tok.to_owned());
        }
    }
}

/// The compile slots a unit builder shares with the compiles of its build script.
struct CcSlots(fs::File, fs::File);

fn cc_slots() -> Option<CcSlots> {
    let fds = env::var("DRVRUST_CC_SLOTS").ok()?;
    let (r, w) = fds.split_once(',')?;
    let open = |fd: &str| Some(unsafe { fs::File::from_raw_fd(fd.parse().ok()?) });
    Some(CcSlots(open(r)?, open(w)?))
}

impl CcSlots {
    /// Runs `cmd` once a slot is free; without usable slots it runs right away.
    fn run(&mut self, cmd: &mut Command) -> io::Result<process::ExitStatus> {
        let held = self.0.read_exact(&mut [0]).is_ok();
        let status = cmd.status();
        if held {
            let _ = self.1.write_all(&[0]);
        }
        status
    }
}

/// Source bytes at which a translation unit is a unity build: it outlasts the
/// compiles queued before it, so it starts without waiting for a slot.
const UNITY_BYTES: usize = 2 << 20;

fn is_unity(args: &[String]) -> bool {
    let source = args.iter().rev().find(|a| {
        !a.starts_with('-') && Path::new(a).extension().is_some_and(|e| e != "o")
    });
    let mut bytes = 0;
    source.is_some_and(|s| count_source(Path::new(s), &mut BTreeSet::new(), &mut bytes))
}

/// Adds the size of `path` and of the files it includes by relative path, each
/// once, to `bytes`. Returns whether that reached `UNITY_BYTES`.
fn count_source(path: &Path, seen: &mut BTreeSet<PathBuf>, bytes: &mut usize) -> bool {
    let Ok(path) = fs::canonicalize(path) else {
        return false;
    };
    if !seen.insert(path.clone()) {
        return false;
    }
    let Ok(text) = fs::read(&path) else {
        return false;
    };
    *bytes += text.len();
    *bytes >= UNITY_BYTES
        || text.split(|&b| b == b'\n').any(|line| {
            line.trim_ascii_start()
                .strip_prefix(b"#include \"")
                .and_then(|rest| rest.split(|&b| b == b'"').next())
                .and_then(|name| str::from_utf8(name).ok())
                .is_some_and(|name| count_source(&path.with_file_name(name), seen, bytes))
        })
}

/// Fast native C compiler wrapper invoked via `CC=.../drvrust-cc`.
/// Bypasses Nix's bash `gcc-wrapper` on compile-only (`-c`/`-S`/`-E`) calls
/// while preserving Nixpkgs include paths (`DRVRUST_CC_CFLAGS` / `libc-cflags` /
/// `cc-cflags` / `NIX_CFLAGS_COMPILE`) and falling back to `$NIX_CC/bin/gcc` for links.
pub fn run_cc(raw_args: &[String]) -> Result<(), String> {
    let is_compile_only = raw_args.iter().any(|a| {
        matches!(
            a.as_str(),
            "-c" | "-S" | "-E" | "--version" | "-dumpversion" | "-dumpmachine"
        )
    });
    let is_assemble = raw_args.iter().any(|a| a == "-c");
    let nix_cc = env::var_os("DRVRUST_CC_NIX_CC")
        .or_else(|| env::var_os("NIX_CC"))
        .map(PathBuf::from);

    if is_compile_only {
        let orig_gcc = env::var_os("DRVRUST_CC_ORIG_GCC")
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| {
                let support = nix_cc.as_ref()?.join("nix-support");
                let orig = fs::read_to_string(support.join("orig-cc")).ok()?;
                let p = PathBuf::from(orig.trim()).join("bin/gcc");
                p.is_file().then_some(p)
            });

        if let Some(gcc) = orig_gcc {
            let mut args: Vec<String> = Vec::with_capacity(raw_args.len() + 18);
            if is_assemble {
                args.push("-pipe".to_owned());
            }
            if let Ok(base_cflags) = env::var("DRVRUST_CC_CFLAGS") {
                for tok in base_cflags.split_whitespace() {
                    args.push(tok.to_owned());
                }
            } else if let Some(ref wrapper_dir) = nix_cc {
                let support = wrapper_dir.join("nix-support");
                push_flag_file(&mut args, &support.join("libc-cflags"));
                push_flag_file(&mut args, &support.join("cc-cflags"));
            }
            if let Ok(cflags) = env::var("NIX_CFLAGS_COMPILE") {
                for tok in cflags.split_whitespace() {
                    args.push(tok.to_owned());
                }
            }
            args.extend(raw_args.iter().cloned());
            if is_assemble
                && let Some(mut slots) = cc_slots()
                && !is_unity(raw_args)
            {
                let status = slots.run(Command::new(&gcc).args(&args));
                let status = status.map_err(|e| format!("running {}: {e}", gcc.display()))?;
                std::process::exit(status.code().unwrap_or(1));
            }
            let err = Command::new(&gcc).args(&args).exec();
            return Err(format!("exec {}: {err}", gcc.display()));
        }
    }

    let fallback = nix_cc
        .map(|d| d.join("bin/gcc"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from("gcc"));
    let err = Command::new(&fallback).args(raw_args).exec();
    Err(format!("exec {}: {err}", fallback.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_test_rustc_args_downgrades_opt_and_strips_lto() {
        let input: Vec<String> = [
            "--crate-name",
            "foo",
            "--test",
            "-C",
            "opt-level=3",
            "-C",
            "lto=thin",
            "-C",
            "embed-bitcode=yes",
            "-Ccodegen-units=16",
            "src/lib.rs",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let got = rewrite_test_rustc_args(&input);
        assert_eq!(
            got,
            vec![
                "--crate-name",
                "foo",
                "--test",
                "-C",
                "opt-level=0",
                "-Ccodegen-units=16",
                "src/lib.rs",
                "-C",
                "embed-bitcode=no",
            ]
        );
    }

    #[test]
    fn rewrite_test_rustc_args_handles_joined_c_flags() {
        let input: Vec<String> = [
            "--crate-name",
            "bar",
            "-Copt-level=s",
            "-Clto=fat",
            "-Cembed-bitcode=yes",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let got = rewrite_test_rustc_args(&input);
        assert_eq!(
            got,
            vec![
                "--crate-name",
                "bar",
                "-Copt-level=0",
                "-C",
                "embed-bitcode=no",
            ]
        );
    }

    #[test]
    fn is_optimized_rustc_follows_last_opt_level() {
        let s = |xs: &[&str]| xs.iter().map(|x| (*x).to_owned()).collect::<Vec<_>>();
        assert!(!is_optimized_rustc(&s(&["--crate-name", "build_script_main"])));
        assert!(!is_optimized_rustc(&s(&["-C", "opt-level=0"])));
        assert!(is_optimized_rustc(&s(&["-C", "opt-level=3"])));
        assert!(is_optimized_rustc(&s(&["-Copt-level=s"])));
        assert!(!is_optimized_rustc(&s(&["-C", "opt-level=3", "-Copt-level=0"])));
    }
}
