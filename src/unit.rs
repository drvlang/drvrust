//! Selective per-crate unit caching for Tier-2 Cargo builds via recursive Nix.
//!
//! Vendored crates.io crates above a size/cost threshold (plus proc-macros and
//! native C/codegen build scripts) are realised as floating content-addressed
//! derivations reading directly from their already-fetched `.tar.gz` store
//! paths (zero source re-upload). Tiny leaf crates compile in place with full
//! Cargo `rmeta` pipelining; their compact artifacts are memoised in the store
//! only when a cached downstream unit needs them.

use crate::nixstore::{DaemonClient, Derivation, DerivationOutput, hash_placeholder, store_dir};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    env, fs, io,
    os::unix::{
        fs::{PermissionsExt, symlink},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::Command,
};

unsafe extern "C" {
    fn nice(inc: i32) -> i32;
    fn pipe(fds: *mut i32) -> i32;
}

/// How many compiles a build script may have spawned per running one.
const CC_QUEUE: usize = 32;

/// A pipe holding one byte per compile `drvrust-cc` may run at once, as `read,write` fds.
fn cc_slots(n: usize) -> Result<String, String> {
    use std::{io::Write, mem::ManuallyDrop, os::fd::FromRawFd};
    let mut fds = [0; 2];
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
        return Err(format!("pipe: {}", io::Error::last_os_error()));
    }
    ManuallyDrop::new(unsafe { fs::File::from_raw_fd(fds[1]) })
        .write_all(&vec![0; n])
        .map_err(|e| format!("filling compile slots: {e}"))?;
    Ok(format!("{},{}", fds[0], fds[1]))
}

// Environment variables that vary per machine or outer build and would defeat reuse.
const VOLATILE: &[&str] = &[
    "out",
    "CARGO_BUILD_JOBS",
    "CARGO_MAKEFLAGS",
    "LD_LIBRARY_PATH",
    "NIX_BUILD_CORES",
    "NIX_BUILD_TOP",
    "NIX_REMOTE",
    "NUM_JOBS",
    "OLDPWD",
    "PWD",
    "RUSTC_WRAPPER",
    "RUSTFLAGS",
    "SHLVL",
    "TEMP",
    "TEMPDIR",
    "TMP",
    "TMPDIR",
    "_",
    "crateList",
    "crateListPath",
];

// Build-script externs that indicate expensive native C/C++/codegen compilation.
const NATIVE_BUILD_EXTERNS: &[&str] = &[
    "cc",
    "cmake",
    "bindgen",
    "cxx_build",
    "prost_build",
    "tonic_build",
    "pkg_config",
    "nasm_rs",
    "autocxx_bindgen",
    "autotools",
    "meson",
];

// Default minimum `.tar.gz` size (bytes) for caching optimized library crates.
// Smaller crates are cheaper to recompile than to round-trip through the store.
const DEFAULT_MIN_ARCHIVE_BYTES: u64 = 50_000;
// Minimum `.tar.gz` size for caching unoptimized (`opt-level=0`) host crates with deps (e.g. `syn`, `cc`).
const HOST_MIN_ARCHIVE_BYTES: u64 = 100_000;

const CRATE_TOKEN: &str = "@DRVRUST_CRATE@";
const DEPS_TOKEN: &str = "@DRVRUST_DEPS@";
const OUT_DIR_TOKEN: &str = "@DRVRUST_OUT_DIR@";

fn env_req(k: &str) -> Result<String, String> {
    env::var(k).map_err(|_| format!("missing env {k}"))
}

fn rewrite(s: &str, map: &[(String, String)]) -> String {
    map.iter()
        .fold(s.to_owned(), |s, (from, to)| s.replace(from, to))
}

fn store_paths(s: &str, store: &str, found: &mut BTreeSet<String>) {
    let prefix = format!("{store}/");
    for (i, _) in s.match_indices(&prefix) {
        let name = &s[i + prefix.len()..];
        let end = name
            .find(|c: char| !(c.is_ascii_alphanumeric() || "+-._".contains(c)))
            .unwrap_or(name.len());
        if end > 33 {
            found.insert(format!("{prefix}{}", &name[..end]));
        }
    }
}

fn in_store(path: &str) -> Option<String> {
    let real = fs::canonicalize(path)
        .ok()?
        .into_os_string()
        .into_string()
        .ok()?;
    real.starts_with(&store_dir()).then_some(real)
}

fn replace_link(target: impl AsRef<Path>, link: &Path) -> Result<(), String> {
    let _ = fs::remove_file(link);
    symlink(target, link).map_err(|e| format!("linking {}: {e}", link.display()))
}

fn strip_random_seed(flags: &str) -> String {
    flags
        .split_whitespace()
        .filter(|tok| !tok.starts_with("-frandom-seed="))
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_encoded_rustflags(val: &str, tmp: &str, vendor: &str) -> String {
    val.split('\x1f')
        .filter(|f| {
            !(f.starts_with("--remap-path-prefix=") && (f.contains(tmp) || f.contains(vendor)))
        })
        .collect::<Vec<_>>()
        .join("\x1f")
}

fn vendor_dir() -> Option<String> {
    if let Ok(v) = env::var("DRVRUST_VENDOR")
        && !v.is_empty()
    {
        return Some(v);
    }
    let tmp = env::var("TMPDIR")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("NIX_BUILD_TOP").ok().filter(|s| !s.is_empty()))?;
    Some(format!("{tmp}/vendor"))
}

/// Look up the store `.tar.gz` archive path for `<name>-<version>` in `crateListPath`.
fn find_crate_archive(krate: &str) -> Option<String> {
    let list_path = env::var("crateListPath").ok()?;
    let text = fs::read_to_string(list_path).ok()?;
    for line in text.lines() {
        let mut cols = line.split('\t');
        let (Some(name), Some(version), Some(_checksum), Some(archive)) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        if krate.len() == name.len() + 1 + version.len()
            && krate.starts_with(name)
            && krate.as_bytes()[name.len()] == b'-'
            && krate.ends_with(version)
        {
            return Some(archive.to_owned());
        }
    }
    None
}

fn dep_stem(path: &str) -> Option<String> {
    let fname = Path::new(path).file_name()?.to_str()?;
    let without_ext = fname
        .strip_suffix(".rlib")
        .or_else(|| fname.strip_suffix(".rmeta"))
        .or_else(|| fname.strip_suffix(".so"))
        .or_else(|| fname.strip_suffix(".dylib"))
        .unwrap_or(fname);
    Some(
        without_ext
            .strip_prefix("lib")
            .unwrap_or(without_ext)
            .to_owned(),
    )
}

fn drvrust_meta_root(target_dir: &Path) -> PathBuf {
    if let Ok(d) = env::var("CARGO_TARGET_DIR") {
        return PathBuf::from(d);
    }
    target_dir.parent().unwrap_or(target_dir).to_path_buf()
}

fn deps_meta_dir(target_dir: &Path) -> PathBuf {
    drvrust_meta_root(target_dir).join(".drvrust-deps")
}

fn store_cache_dir(target_dir: &Path) -> PathBuf {
    drvrust_meta_root(target_dir).join(".drvrust-store")
}

fn write_deps_record(target_dir: &Path, key: &str, extern_paths: &[String]) {
    if key.is_empty() {
        return;
    }
    let dir = deps_meta_dir(target_dir);
    let _ = fs::create_dir_all(&dir);
    let tmp_file = dir.join(format!("{key}.{}.tmp", std::process::id()));
    let final_file = dir.join(format!("{key}.deps"));
    if fs::write(&tmp_file, extern_paths.join("\n")).is_ok() {
        let _ = fs::rename(&tmp_file, &final_file);
    }
}

fn read_deps_record(target_dir: &Path, key: &str) -> Option<Vec<String>> {
    let text = fs::read_to_string(deps_meta_dir(target_dir).join(format!("{key}.deps"))).ok()?;
    Some(
        text.lines()
            .filter(|l| !l.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

fn record_store_link(cache_dir: &Path, cache_key: &str, store_path: &str) {
    let _ = fs::create_dir_all(cache_dir);
    let link = cache_dir.join(cache_key);
    let tmp_link = cache_dir.join(format!("{cache_key}.{}.tmp", std::process::id()));
    let _ = fs::remove_file(&tmp_link);
    if symlink(store_path, &tmp_link).is_ok() {
        let _ = fs::rename(&tmp_link, &link);
    }
}

fn lookup_store_link(cache_dir: &Path, cache_key: &str) -> Option<String> {
    let target = fs::read_link(cache_dir.join(cache_key)).ok()?;
    let s = target.to_str()?;
    s.starts_with(&store_dir()).then(|| s.to_owned())
}

/// Memoised single-file or small-directory `add_to_store` keyed by `cache_key`
/// under `$target/.drvrust-store/` so parallel units upload each tiny dep once.
fn add_to_store_cached(
    daemon: &mut Option<DaemonClient>,
    cache_dir: &Path,
    cache_key: &str,
    store_name: &str,
    src_path: &Path,
) -> Result<String, String> {
    if let Some(s) = lookup_store_link(cache_dir, cache_key) {
        return Ok(s);
    }
    let d = match daemon {
        Some(d) => d,
        None => daemon.insert(DaemonClient::connect(&env_req("NIX_REMOTE")?)?),
    };
    let store_path = d.add_to_store(store_name, src_path)?;
    record_store_link(cache_dir, cache_key, &store_path);
    Ok(store_path)
}

fn is_dir_empty(path: &Path) -> bool {
    match fs::read_dir(path) {
        Ok(mut rd) => rd.next().is_none(),
        Err(_) => false,
    }
}

fn is_native_build_script(argv: &[String], tar_size: u64) -> bool {
    if tar_size >= 1_000_000 {
        return true;
    }
    for pair in argv.windows(2).filter(|p| p[0] == "--extern") {
        let name = pair[1]
            .split_once('=')
            .map_or(pair[1].as_str(), |(n, _)| n);
        if NATIVE_BUILD_EXTERNS.contains(&name) {
            return true;
        }
    }
    false
}

fn min_archive_bytes() -> u64 {
    env::var("DRVRUST_UNIT_MIN_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_MIN_ARCHIVE_BYTES)
}

struct Unit {
    daemon: DaemonClient,
    map: Vec<(String, String)>,
    extra_env: BTreeMap<String, String>,
    keep_encoded_rustflags: bool,
}

impl Unit {
    fn new(
        daemon: Option<DaemonClient>,
        krate: &str,
        crate_dir: &str,
        archive: &str,
    ) -> Result<Self, String> {
        let daemon = match daemon {
            Some(d) => d,
            None => DaemonClient::connect(&env_req("NIX_REMOTE")?)?,
        };
        let mut extra_env = BTreeMap::new();
        extra_env.insert("DRVRUST_CRATE_ARCHIVE".into(), archive.to_owned());
        extra_env.insert("DRVRUST_KRATE".into(), krate.to_owned());
        Ok(Self {
            daemon,
            map: vec![(crate_dir.to_owned(), CRATE_TOKEN.to_owned())],
            extra_env,
            keep_encoded_rustflags: false,
        })
    }

    fn realise(&mut self, name: &str, argv: &[String]) -> Result<String, String> {
        let exe = env::current_exe()
            .map_err(|e| format!("locating worker: {e}"))?
            .to_string_lossy()
            .into_owned();
        let store = store_dir();
        let worker = if exe.starts_with(&store) {
            exe
        } else {
            env::var("RUSTC_WRAPPER")
                .ok()
                .filter(|w| w.starts_with(&store))
                .ok_or_else(|| format!("worker {exe} is not in {store}"))?
        };
        let tmp = env_req("NIX_BUILD_TOP")?;
        let vendor = vendor_dir().ok_or("missing vendor directory")?;
        let outer_out = env_req("out")?;
        let out = hash_placeholder("out");
        self.map.push((outer_out, out.clone()));
        let system = env_req("system")?;

        let mut drv_env: BTreeMap<String, String> = BTreeMap::new();
        for (k, v) in env::vars() {
            if VOLATILE.contains(&k.as_str())
                || (k.starts_with("DRVRUST_") && !k.starts_with("DRVRUST_CC_"))
            {
                continue;
            }
            if k == "CARGO_ENCODED_RUSTFLAGS" {
                if !self.keep_encoded_rustflags {
                    continue;
                }
                let cleaned = strip_encoded_rustflags(&v, &tmp, &vendor);
                let rewritten = rewrite(&cleaned, &self.map);
                if !rewritten.starts_with(&tmp) {
                    drv_env.insert(k, rewritten);
                }
                continue;
            }
            let val = if k == "NIX_CFLAGS_COMPILE" {
                strip_random_seed(&v)
            } else {
                v
            };
            let rewritten = rewrite(&val, &self.map);
            if !rewritten.starts_with(&tmp) && !rewritten.starts_with(&vendor) {
                drv_env.insert(k, rewritten);
            }
        }
        for (k, v) in &self.extra_env {
            drv_env.insert(k.clone(), v.clone());
        }
        for (k, v) in [
            ("__contentAddressed", "1"),
            ("builder", &worker),
            ("name", name),
            ("out", &out),
            ("outputHashAlgo", "sha256"),
            ("outputHashMode", "recursive"),
            // A unit is cheaper to build than to offer to a remote builder first.
            ("preferLocalBuild", "1"),
            ("system", &system),
        ] {
            drv_env.insert(k.into(), v.into());
        }

        let mut args = vec!["internal-unit".to_owned()];
        args.extend(argv.iter().cloned());

        let mut input_srcs = BTreeSet::new();
        let store = store_dir();
        for s in args.iter().chain(drv_env.values()) {
            store_paths(s, &store, &mut input_srcs);
        }

        let drv = Derivation {
            outputs: vec![DerivationOutput {
                name: "out".into(),
                path: String::new(),
                hash_algo: "r:sha256".into(),
                hash: String::new(),
            }],
            input_drvs: BTreeMap::new(),
            input_srcs,
            platform: system,
            builder: worker,
            args,
            env: drv_env,
        };
        let drv_path = self.daemon.add_text_to_store(
            &format!("{name}.drv"),
            &drv.to_aterm(),
            &drv.references(),
        )?;
        self.daemon.build(&drv_path)
    }
}

/// `RUSTC_WRAPPER`: `argv` is the real rustc followed by Cargo's arguments.
pub fn rustc(argv: &[String]) -> Result<(), String> {
    let direct = || -> Result<(), String> {
        let err = if let Ok(inner) = env::var("DRVRUST_INNER_RUSTC_WRAPPER")
            && !inner.is_empty()
        {
            Command::new(&inner).args(argv).exec()
        } else {
            Command::new(&argv[0]).args(&argv[1..]).exec()
        };
        Err(format!("running {}: {err}", argv[0]))
    };

    if env::var("DRVRUST_FAST_TEST").as_deref() == Ok("1") {
        return direct();
    }
    let Some(vendor) = vendor_dir() else {
        return direct();
    };
    let Ok(tmp) = env::var("NIX_BUILD_TOP") else {
        return direct();
    };
    if env::var_os("NIX_REMOTE").is_none() {
        return direct();
    }

    let prefix = format!("{vendor}/");
    let Some(source) = argv
        .iter()
        .find_map(|a| a.strip_prefix(&prefix).filter(|a| a.ends_with(".rs")))
    else {
        return direct();
    };
    let krate = source.split('/').next().unwrap_or(source);
    let crate_dir = format!("{prefix}{krate}");

    // Parse key Cargo flags once.
    let mut crate_name = "";
    let mut extra_filename = "";
    let mut target_dir = "";
    let mut is_proc_macro = false;
    let mut is_linking = false;
    let mut is_optimized = false;
    let mut direct_externs: Vec<(String, String)> = Vec::new();
    {
        let mut it = argv[1..].iter();
        while let Some(arg) = it.next() {
            match arg.as_str() {
                "--crate-name" => {
                    if let Some(v) = it.next() {
                        crate_name = v.as_str();
                    }
                }
                "--out-dir" => {
                    if let Some(v) = it.next() {
                        target_dir = v.as_str();
                    }
                }
                "--crate-type" => {
                    if let Some(v) = it.next() {
                        if v == "proc-macro" {
                            is_proc_macro = true;
                            is_linking = true;
                        } else if matches!(v.as_str(), "bin" | "cdylib" | "dylib" | "staticlib") {
                            is_linking = true;
                        }
                    }
                }
                "-C" => {
                    if let Some(v) = it.next() {
                        if let Some(ef) = v.strip_prefix("extra-filename=") {
                            extra_filename = ef;
                        } else if let Some(lvl) = v.strip_prefix("opt-level=")
                            && lvl != "0"
                        {
                            is_optimized = true;
                        }
                    }
                }
                "--extern" => {
                    if let Some(v) = it.next()
                        && let Some((name, path)) = v.split_once('=')
                    {
                        direct_externs.push((name.to_owned(), path.to_owned()));
                    }
                }
                _ => {
                    if let Some(ef) = arg.strip_prefix("-Cextra-filename=") {
                        extra_filename = ef;
                    } else if let Some(lvl) = arg.strip_prefix("-Copt-level=")
                        && lvl != "0"
                    {
                        is_optimized = true;
                    }
                }
            }
        }
    }

    let is_build_script = crate_name.starts_with("build_script_");
    if is_build_script {
        is_linking = true;
    }

    let target_dir_path = Path::new(target_dir);
    let self_key = format!("{crate_name}{extra_filename}");
    let extern_paths_only: Vec<String> = direct_externs.iter().map(|(_, p)| p.clone()).collect();

    // Always record direct externs for vendored crates so downstream cached units
    // can reconstruct the exact transitive dep graph without O(N^2) symlinks in $out.
    if !target_dir.is_empty() && !is_build_script {
        write_deps_record(target_dir_path, &self_key, &extern_paths_only);
    }

    let Some(archive) = find_crate_archive(krate) else {
        return direct();
    };
    let tar_size = fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
    let has_cached_out_dir = env::var("OUT_DIR")
        .ok()
        .is_some_and(|d| in_store(&d).is_some());
    // The Rust wrapper of a huge C-source archive (e.g. aws-lc-sys) starts when the
    // longest native build ends, so it and its direct dependents head the tail of a
    // cold build, where a unit's loss of Cargo's rmeta pipelining costs the most.
    let wraps_native = has_cached_out_dir && tar_size >= 4_000_000;
    let late_marker = |key: &str| deps_meta_dir(target_dir_path).join(format!("{key}.late"));
    if wraps_native {
        let _ = fs::write(late_marker(&self_key), "");
    }
    let late = wraps_native
        || direct_externs
            .iter()
            .any(|(_, p)| dep_stem(p).is_some_and(|key| late_marker(&key).exists()));
    let should_cache = if is_build_script {
        is_native_build_script(argv, tar_size)
    } else if is_proc_macro {
        true
    } else if late {
        false
    } else if is_optimized {
        tar_size >= min_archive_bytes() && !direct_externs.is_empty()
    } else {
        tar_size >= HOST_MIN_ARCHIVE_BYTES && !direct_externs.is_empty()
    };
    if !should_cache || target_dir.is_empty() {
        return direct();
    }

    // Resolve the full transitive dependency closure via BFS over `.drvrust-deps`.
    // For non-linking `lib` crates, normalise `.rlib` deps to sibling `.rmeta`
    // so cache keys are invariant to Cargo's rmeta pipelining race.
    let cache_dir = store_cache_dir(target_dir_path);
    let mut daemon: Option<DaemonClient> = None;
    let mut visited: BTreeSet<String> = BTreeSet::new();
    let mut queue: VecDeque<String> = VecDeque::new();
    let mut dep_entries: BTreeSet<String> = BTreeSet::new();
    let mut extern_rewrites: Vec<(String, String)> = Vec::new();

    let normalize_dep = |p: &str| -> String {
        if is_linking {
            if let Some(stem) = p.strip_suffix(".rmeta") {
                let rlib = format!("{stem}.rlib");
                if Path::new(&rlib).exists() {
                    return rlib;
                }
            }
        } else if let Some(stem) = p.strip_suffix(".rlib") {
            let rmeta = format!("{stem}.rmeta");
            if Path::new(&rmeta).exists() {
                return rmeta;
            }
        }
        p.to_owned()
    };

    for (_, path) in &direct_externs {
        let norm = normalize_dep(path);
        let fname = Path::new(&norm)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("");
        extern_rewrites.push((path.clone(), format!("{DEPS_TOKEN}/{fname}")));
        if visited.insert(norm.clone()) {
            queue.push_back(norm);
        }
    }

    while let Some(dep_path) = queue.pop_front() {
        let Some(fname) = Path::new(&dep_path).file_name().and_then(|s| s.to_str()) else {
            return direct();
        };
        let key = dep_stem(&dep_path).unwrap_or_default();
        let dep_dir = Path::new(&dep_path).parent().unwrap_or(target_dir_path);
        let dep_cache_dir = store_cache_dir(dep_dir);
        let store_path = if let Some(real) = lookup_store_link(&dep_cache_dir, fname)
            .or_else(|| in_store(&dep_path))
        {
            real
        } else {
            // Must be a tracked tiny vendored crate (not a workspace crate).
            if read_deps_record(dep_dir, &key).is_none() {
                return direct();
            }
            add_to_store_cached(&mut daemon, &dep_cache_dir, fname, fname, Path::new(&dep_path))?
        };
        dep_entries.insert(format!("{store_path}\t{fname}"));
        if let Some(trans) = read_deps_record(dep_dir, &key) {
            for t in trans {
                let norm = normalize_dep(&t);
                if visited.insert(norm.clone()) {
                    queue.push_back(norm);
                }
            }
        }
    }

    // Handle OUT_DIR: store symlink (cached heavy build script), empty dir (most crates),
    // or small in-place generated dir (uploaded once).
    let mut empty_out_dir = false;
    let mut out_dir_rewrite: Option<(String, String)> = None;
    let orig_out_dir = env::var("OUT_DIR").ok();
    if let Some(dir) = &orig_out_dir {
        if let Some(real) = in_store(dir) {
            out_dir_rewrite = Some((dir.clone(), real));
        } else if is_dir_empty(Path::new(dir)) {
            empty_out_dir = true;
            out_dir_rewrite = Some((dir.clone(), OUT_DIR_TOKEN.to_owned()));
        } else {
            let bkey = Path::new(dir)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
                .unwrap_or(krate);
            let real = add_to_store_cached(
                &mut daemon,
                &cache_dir,
                &format!("outdir-{bkey}"),
                &format!("{krate}-out"),
                Path::new(dir),
            )?;
            out_dir_rewrite = Some((dir.clone(), real));
        }
    }

    let mut unit = Unit::new(daemon, krate, &crate_dir, &archive)?;
    if !dep_entries.is_empty() {
        unit.extra_env.insert(
            "DRVRUST_DEP_FILES".into(),
            dep_entries.into_iter().collect::<Vec<_>>().join("\n"),
        );
    }
    if empty_out_dir {
        unit.extra_env.insert("DRVRUST_EMPTY_OUT_DIR".into(), "1".into());
    }
    unit.map.extend(extern_rewrites);
    if let Some((from, to)) = &out_dir_rewrite {
        unit.map.push((from.clone(), to.clone()));
    }

    let mut args = vec![argv[0].clone()];
    if let Some((_, to)) = &out_dir_rewrite
        && !empty_out_dir
    {
        args.push(format!("--remap-path-prefix={to}=/build/{krate}"));
    }

    let mut rest = argv[1..].iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--out-dir" => {
                let _ = rest.next().ok_or("--out-dir without a value")?;
                args.extend([arg.clone(), hash_placeholder("out")]);
            }
            "-L" if rest
                .as_slice()
                .first()
                .is_some_and(|v| v.starts_with("dependency=")) =>
            {
                rest.next();
            }
            a if a.starts_with("--remap-path-prefix=")
                && (a.contains(&tmp) || a.contains(&vendor)) => {}
            _ => {
                args.push(rewrite(arg, &unit.map));
            }
        }
    }

    let out = unit.realise(&format!("{krate}-{crate_name}"), &args)?;
    let out_dir_str = orig_out_dir.as_deref().unwrap_or("");
    for entry in fs::read_dir(&out).map_err(|e| format!("reading {out}: {e}"))? {
        let entry = entry.map_err(|e| format!("reading {out}: {e}"))?;
        let fname = entry.file_name();
        let fname_str = fname.to_string_lossy();
        let dst = target_dir_path.join(&fname);
        if fname_str.ends_with(".d") {
            // Rewrite dep-info into a real local file so Cargo sees valid paths.
            let raw = fs::read_to_string(entry.path())
                .map_err(|e| format!("reading {}: {e}", entry.path().display()))?;
            let mut fixed = raw
                .replace(CRATE_TOKEN, &crate_dir)
                .replace(DEPS_TOKEN, target_dir)
                .replace(&out, target_dir);
            if !out_dir_str.is_empty() {
                fixed = fixed.replace(OUT_DIR_TOKEN, out_dir_str);
            }
            fs::write(&dst, fixed).map_err(|e| format!("writing {}: {e}", dst.display()))?;
        } else if is_build_script && dst.extension().is_none() {
            replace_link(entry.path(), &target_dir_path.join("exe"))?;
            // Copy the worker binary instead of symlinking so the build-script binary
            // gets a fresh mtime (preventing a subsequent `cargo test` from seeing
            // 1970 store mtimes and recompiling the build script + its dependents).
            let exe = env::current_exe().map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&dst);
            fs::copy(&exe, &dst)
                .map_err(|e| format!("copying {} -> {}: {e}", exe.display(), dst.display()))?;
            let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o755));
        } else {
            // Record the store path for zero-upload downstream reuse, and copy the
            // artifact into `$target_dir` so its mtime is NOW (preventing Cargo's
            // second `cargo test` invocation from seeing stale 1970 store mtimes).
            let src_str = entry.path().to_string_lossy().into_owned();
            record_store_link(&cache_dir, &fname_str, &src_str);
            let _ = fs::remove_file(&dst);
            fs::copy(entry.path(), &dst)
                .map_err(|e| format!("copying {} -> {}: {e}", entry.path().display(), dst.display()))?;
        }
    }

    Ok(())
}

/// Stands in for a heavy vendored crate's compiled build script when Cargo runs it.
pub fn build_script(arg0: &str) -> Result<(), String> {
    let exe = in_store(&Path::new(arg0).with_file_name("exe").to_string_lossy())
        .ok_or("build script program is not in the store")?;
    let out_dir = env_req("OUT_DIR")?;
    let manifest_dir = env_req("CARGO_MANIFEST_DIR")?;
    let krate = manifest_dir.rsplit('/').next().unwrap_or(&manifest_dir);
    let archive = find_crate_archive(krate)
        .ok_or_else(|| format!("missing archive in crateList for {krate}"))?;

    let mut unit = Unit::new(None, krate, &manifest_dir, &archive)?;
    unit.keep_encoded_rustflags = true;
    unit.map.push((
        out_dir.clone(),
        format!("{}/out", hash_placeholder("out")),
    ));
    let out = unit.realise(&format!("{krate}-build-script-run"), &[exe])?;
    let mut output = fs::File::open(format!("{out}/output"))
        .map_err(|e| format!("reading {out}/output: {e}"))?;
    io::copy(&mut output, &mut io::stdout()).map_err(|e| format!("writing output: {e}"))?;
    let _ = fs::remove_dir(&out_dir);
    replace_link(format!("{out}/out"), Path::new(&out_dir))
}

/// Builder of a unit derivation: extracts the crate `.tar.gz` into `$TMPDIR/crate`
/// and runs `argv` (rustc or build-script) the way Cargo would have.
pub fn internal(argv: &[String]) -> Result<(), String> {
    let out = env_req("out")?;
    // Nix reuses the output path of a build that was killed, partial files included.
    let _ = fs::remove_dir_all(&out);
    fs::create_dir_all(&out).map_err(|e| format!("mkdir {out}: {e}"))?;
    let tmp = PathBuf::from(env::var("TMPDIR").unwrap_or_else(|_| "/tmp".into()));

    let archive = env_req("DRVRUST_CRATE_ARCHIVE")?;
    let krate = env_req("DRVRUST_KRATE")?;
    let is_build_script_run = env::var("OUT_DIR")
        .ok()
        .is_some_and(|dir| dir.starts_with(&out));
    let tar_size = fs::metadata(&archive).map(|m| m.len()).unwrap_or(0);
    if is_build_script_run {
        // Give smaller native build scripts (e.g. ring) lower priority than
        // multi-MB C libraries (e.g. aws-lc-sys) so the critical-path C build isn't starved.
        if tar_size < 3_000_000 {
            unsafe {
                nice(19);
            }
        }
    } else {
        let is_build_script = argv
            .windows(2)
            .any(|w| w[0] == "--crate-name" && w[1].starts_with("build_script_"));
        let is_proc_macro = argv
            .windows(2)
            .any(|w| w[0] == "--crate-type" && w[1] == "proc-macro");
        if !is_build_script && (crate::linker::is_optimized_rustc(argv) || is_proc_macro) {
            // Lower priority of cached optimized-library and proc-macro compilations
            // (including tarball extraction) so native C build scripts aren't starved for
            // CPU. Unoptimized host libraries (e.g. `cc`) lead to those scripts and keep
            // normal priority.
            unsafe {
                nice(19);
            }
        }
    }

    let crate_dir = tmp.join("crate");
    let mut extractor = crate::tar_gz::CrateExtractor::new()?;
    extractor.extract_crate(Path::new(&archive), &crate_dir, false)?;
    let crate_dir_str = crate_dir.to_string_lossy().into_owned();

    let deps_dir = tmp.join("deps");
    let deps_dir_str = deps_dir.to_string_lossy().into_owned();
    let has_deps = if let Ok(dep_list) = env::var("DRVRUST_DEP_FILES") {
        fs::create_dir_all(&deps_dir).map_err(|e| format!("mkdir {}: {e}", deps_dir.display()))?;
        let mut any = false;
        for line in dep_list.lines() {
            if let Some((store_path, orig_name)) = line.split_once('\t') {
                let _ = symlink(store_path, deps_dir.join(orig_name));
                any = true;
            }
        }
        any
    } else {
        false
    };

    let empty_out_dir = if env::var("DRVRUST_EMPTY_OUT_DIR").as_deref() == Ok("1") {
        let d = tmp.join("empty_out");
        fs::create_dir_all(&d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
        Some(d.to_string_lossy().into_owned())
    } else {
        None
    };

    let mut repl = vec![
        (CRATE_TOKEN.to_owned(), crate_dir_str.clone()),
        (DEPS_TOKEN.to_owned(), deps_dir_str.clone()),
    ];
    if let Some(d) = &empty_out_dir {
        repl.push((OUT_DIR_TOKEN.to_owned(), d.clone()));
    }

    let program = argv.first().ok_or("internal-unit: missing command")?;

    let mut cmd = Command::new(program);
    cmd.env_clear();
    for (k, v) in env::vars() {
        if k.starts_with("DRVRUST_") && !k.starts_with("DRVRUST_CC_") {
            continue;
        }
        cmd.env(&k, rewrite(&v, &repl));
    }
    cmd.current_dir(&crate_dir);

    for arg in &argv[1..] {
        cmd.arg(rewrite(arg, &repl));
    }

    if is_build_script_run {
        let dir = env_req("OUT_DIR")?;
        fs::create_dir_all(&dir).map_err(|e| format!("mkdir {dir}: {e}"))?;
        let output = fs::File::create(format!("{out}/output")).map_err(|e| e.to_string())?;
        let cores: usize = env_req("NIX_BUILD_CORES")?.parse().unwrap_or(1);
        // cc-rs polls for finished compiles and leaves their slots idle meanwhile.
        // Let it spawn ahead; drvrust-cc admits `cores` compiles at a time.
        cmd.stdout(output)
            .env("NUM_JOBS", (cores * CC_QUEUE).to_string())
            .env("DRVRUST_CC_SLOTS", cc_slots(cores)?);
        // Keep $TMPDIR out of any compiled C debug info.
        let mut cflags = env::var("NIX_CFLAGS_COMPILE").unwrap_or_default();
        if !cflags.is_empty() {
            cflags.push(' ');
        }
        cflags.push_str(&format!("-ffile-prefix-map={}={}", tmp.display(), "/build"));
        cmd.env("NIX_CFLAGS_COMPILE", cflags);
    } else {
        cmd.arg(format!("--remap-path-prefix={crate_dir_str}=/vendor/{krate}"));
        if let Some(d) = &empty_out_dir {
            cmd.arg(format!("--remap-path-prefix={d}=/build/{krate}"));
        }
        if has_deps {
            cmd.args(["-L".to_owned(), format!("dependency={deps_dir_str}")]);
        }
    }

    let status = cmd
        .status()
        .map_err(|e| format!("running {program}: {e}"))?;
    if !status.success() {
        return Err(format!("{program} failed: {status}"));
    }

    // Scrub ephemeral $TMPDIR paths from `.d` dep-info files so outputs stay CA-clean.
    if !is_build_script_run {
        for entry in fs::read_dir(&out).map_err(|e| format!("reading {out}: {e}"))? {
            let entry = entry.map_err(|e| format!("reading {out}: {e}"))?;
            if entry.file_name().to_string_lossy().ends_with(".d") {
                let p = entry.path();
                if let Ok(text) = fs::read_to_string(&p) {
                    let mut scrubbed = text
                        .replace(&crate_dir_str, CRATE_TOKEN)
                        .replace(&deps_dir_str, DEPS_TOKEN);
                    if let Some(d) = &empty_out_dir {
                        scrubbed = scrubbed.replace(d, OUT_DIR_TOKEN);
                    }
                    let _ = fs::write(&p, scrubbed);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_store_paths_from_flags() {
        let mut found = BTreeSet::new();
        let s = "-C link-arg=-B/nix/store/0123456789abcdef0123456789abcdef-lld-slim/bin \
                 --extern foo=/nix/store/fedcba9876543210fedcba9876543210-foo-1.0/libfoo.rmeta";
        store_paths(s, "/nix/store", &mut found);
        assert!(found.contains("/nix/store/0123456789abcdef0123456789abcdef-lld-slim"));
        assert!(found.contains("/nix/store/fedcba9876543210fedcba9876543210-foo-1.0"));
        assert_eq!(found.len(), 2);
    }

    #[test]
    fn strips_volatile_cflags_and_rustflags() {
        assert_eq!(
            strip_random_seed("-O2 -frandom-seed=abcdef1234 -fPIC"),
            "-O2 -fPIC"
        );
        let encoded = "--remap-path-prefix=/build/nix-123/src=/src\x1f\
                       -C\x1flink-arg=-fuse-ld=lld\x1f\
                       --remap-path-prefix=/build/nix-123/vendor=/vendor";
        assert_eq!(
            strip_encoded_rustflags(encoded, "/build/nix-123", "/build/nix-123/vendor"),
            "-C\x1flink-arg=-fuse-ld=lld"
        );
    }

    #[test]
    fn dep_stem_strips_lib_prefix_and_extensions() {
        assert_eq!(
            dep_stem("/tmp/deps/libtokio-abc123.rmeta").as_deref(),
            Some("tokio-abc123")
        );
        assert_eq!(
            dep_stem("/tmp/deps/libserde_derive-def456.so").as_deref(),
            Some("serde_derive-def456")
        );
        assert_eq!(
            dep_stem("/tmp/deps/libhttp-111.rlib").as_deref(),
            Some("http-111")
        );
    }

    #[test]
    fn detects_native_build_scripts() {
        let with_cc: Vec<String> = ["--extern", "cc=/tmp/libcc.rlib"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(is_native_build_script(&with_cc, 10_000));

        let plain: Vec<String> = ["--extern", "autocfg=/tmp/libautocfg.rlib"]
            .into_iter()
            .map(String::from)
            .collect();
        assert!(!is_native_build_script(&plain, 10_000));
        assert!(is_native_build_script(&plain, 2_000_000));
    }
}
