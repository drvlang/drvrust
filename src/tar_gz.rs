//! Minimal libz gzip decompressor and POSIX/GNU/PAX tar extractor.

use crate::sha256::{Sha256, hex_lower};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    ffi::{c_char, c_int, c_uint, c_ulong, c_void},
    fs::{self, File},
    io::{Read, Write},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    ptr,
};

#[repr(C)]
struct ZStream {
    next_in: *const u8,
    avail_in: c_uint,
    total_in: c_ulong,
    next_out: *mut u8,
    avail_out: c_uint,
    total_out: c_ulong,
    msg: *const c_char,
    state: *mut c_void,
    zalloc: *mut c_void,
    zfree: *mut c_void,
    opaque: *mut c_void,
    data_type: c_int,
    adler: c_ulong,
    reserved: c_ulong,
}

const Z_NO_FLUSH: c_int = 0;
const Z_OK: c_int = 0;
const Z_STREAM_END: c_int = 1;
const Z_BUF_ERROR: c_int = -5;

#[link(name = "z")]
unsafe extern "C" {
    fn zlibVersion() -> *const c_char;
    fn inflateInit2_(
        strm: *mut ZStream,
        window_bits: c_int,
        version: *const c_char,
        stream_size: c_int,
    ) -> c_int;
    fn inflate(strm: *mut ZStream, flush: c_int) -> c_int;
    fn inflateReset(strm: *mut ZStream) -> c_int;
    fn inflateEnd(strm: *mut ZStream) -> c_int;
}

struct ZStreamGuard(Box<ZStream>);

impl ZStreamGuard {
    fn new() -> Result<Self, String> {
        let mut strm = Box::new(ZStream {
            next_in: ptr::null(),
            avail_in: 0,
            total_in: 0,
            next_out: ptr::null_mut(),
            avail_out: 0,
            total_out: 0,
            msg: ptr::null(),
            state: ptr::null_mut(),
            zalloc: ptr::null_mut(),
            zfree: ptr::null_mut(),
            opaque: ptr::null_mut(),
            data_type: 0,
            adler: 0,
            reserved: 0,
        });
        let rc = unsafe {
            inflateInit2_(
                &mut *strm,
                15 + 16,
                zlibVersion(),
                std::mem::size_of::<ZStream>() as c_int,
            )
        };
        if rc != Z_OK {
            return Err(format!("zlib inflateInit2 failed: {rc}"));
        }
        Ok(Self(strm))
    }

    fn reset(&mut self) -> Result<(), String> {
        let r = unsafe { inflateReset(&mut *self.0) };
        if r != Z_OK {
            return Err(format!("zlib inflateReset failed: {r}"));
        }
        Ok(())
    }
}

impl Drop for ZStreamGuard {
    fn drop(&mut self) {
        unsafe {
            inflateEnd(&mut *self.0);
        }
    }
}

struct StreamSource<'a> {
    strm: Option<&'a mut ZStreamGuard>,
    input: &'a [u8],
    in_pos: usize,
    eof: bool,
    buf: &'a mut [u8],
    pos: usize,
    end: usize,
}

impl<'a> StreamSource<'a> {
    fn gzip(strm: &'a mut ZStreamGuard, input: &'a [u8], buf: &'a mut [u8]) -> Result<Self, String> {
        strm.reset()?;
        Ok(Self {
            strm: Some(strm),
            input,
            in_pos: 0,
            eof: false,
            buf,
            pos: 0,
            end: 0,
        })
    }

    fn raw(input: &'a [u8], buf: &'a mut [u8]) -> Self {
        Self {
            strm: None,
            input,
            in_pos: 0,
            eof: false,
            buf,
            pos: 0,
            end: 0,
        }
    }

    fn available(&self) -> usize {
        self.end - self.pos
    }

    fn fill(&mut self) -> Result<usize, String> {
        if self.pos == self.end {
            self.pos = 0;
            self.end = 0;
        } else if self.pos > 0 {
            self.buf.copy_within(self.pos..self.end, 0);
            self.end -= self.pos;
            self.pos = 0;
        }
        if self.eof || self.end == self.buf.len() {
            return Ok(self.available());
        }
        let Some(strm) = self.strm.as_deref_mut() else {
            let rem = &self.input[self.in_pos..];
            if rem.is_empty() {
                self.eof = true;
                return Ok(self.available());
            }
            let take = rem.len().min(self.buf.len() - self.end);
            self.buf[self.end..self.end + take].copy_from_slice(&rem[..take]);
            self.in_pos += take;
            self.end += take;
            if self.in_pos == self.input.len() {
                self.eof = true;
            }
            return Ok(self.available());
        };
        loop {
            let rem = &self.input[self.in_pos..];
            let avail_in = rem.len().min(u32::MAX as usize);
            let out_space = self.buf.len() - self.end;
            if out_space == 0 {
                return Ok(self.available());
            }
            strm.0.next_in = rem.as_ptr();
            strm.0.avail_in = avail_in as c_uint;
            strm.0.next_out = unsafe { self.buf.as_mut_ptr().add(self.end) };
            strm.0.avail_out = out_space as c_uint;
            let rc = unsafe { inflate(&mut *strm.0, Z_NO_FLUSH) };
            let consumed = avail_in - strm.0.avail_in as usize;
            let produced = out_space - strm.0.avail_out as usize;
            self.in_pos += consumed;
            self.end += produced;
            match rc {
                Z_OK => {
                    if consumed == 0 && produced == 0 {
                        return Err("truncated gzip stream".into());
                    }
                    if produced > 0 {
                        return Ok(self.available());
                    }
                }
                Z_STREAM_END => {
                    if self.in_pos < self.input.len()
                        && self.input[self.in_pos..].starts_with(&[0x1f, 0x8b])
                    {
                        strm.reset()?;
                        if produced > 0 {
                            return Ok(self.available());
                        }
                    } else {
                        self.eof = true;
                        return Ok(self.available());
                    }
                }
                Z_BUF_ERROR if produced > 0 => return Ok(self.available()),
                _ => return Err(format!("zlib inflate failed: {rc}")),
            }
        }
    }

    fn read_header(&mut self, hdr: &mut [u8; 512]) -> Result<bool, String> {
        let mut filled = 0usize;
        while filled < 512 {
            if self.available() == 0 {
                if self.fill()? == 0 {
                    return if filled == 0 {
                        Ok(false)
                    } else {
                        Err("truncated tar archive".into())
                    };
                }
            }
            let take = (512 - filled).min(self.available());
            hdr[filled..filled + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            filled += take;
        }
        Ok(true)
    }

    fn read_exact_vec(&mut self, mut n: usize, dst: &mut Vec<u8>) -> Result<(), String> {
        dst.clear();
        dst.reserve(n);
        while n > 0 {
            if self.available() == 0 && self.fill()? == 0 {
                return Err("truncated tar archive".into());
            }
            let take = n.min(self.available());
            dst.extend_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            n -= take;
        }
        Ok(())
    }

    fn skip(&mut self, mut n: usize) -> Result<(), String> {
        while n > 0 {
            if self.available() == 0 && self.fill()? == 0 {
                return Ok(());
            }
            let take = n.min(self.available());
            self.pos += take;
            n -= take;
        }
        Ok(())
    }

    fn copy_to_file(
        &mut self,
        mut n: usize,
        file: &mut File,
        mut hasher: Option<&mut Sha256>,
    ) -> Result<(), String> {
        while n > 0 {
            if self.available() == 0 && self.fill()? == 0 {
                return Err("truncated tar archive".into());
            }
            let take = n.min(self.available());
            let chunk = &self.buf[self.pos..self.pos + take];
            file.write_all(chunk).map_err(|e| format!("write error: {e}"))?;
            if let Some(h) = hasher.as_deref_mut() {
                h.update(chunk);
            }
            self.pos += take;
            n -= take;
        }
        Ok(())
    }
}

fn parse_octal(field: &[u8]) -> Result<u64, String> {
    if field.first() == Some(&0x80) {
        // GNU base-256 extension
        let mut val = 0u64;
        for &b in &field[1..] {
            val = (val << 8) | (b as u64);
        }
        return Ok(val);
    }
    let s = std::str::from_utf8(field)
        .map_err(|_| "non-utf8 tar header number")?
        .trim_matches(|c: char| c == '\0' || c == ' ');
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|e| format!("invalid tar octal {s:?}: {e}"))
}

fn cstr_trim(field: &[u8]) -> Cow<'_, str> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end])
}

fn parse_pax_path(data: &[u8]) -> Option<String> {
    let mut pos = 0;
    while pos < data.len() {
        let sp = data[pos..].iter().position(|&b| b == b' ')?;
        let len: usize = std::str::from_utf8(&data[pos..pos + sp]).ok()?.parse().ok()?;
        if len == 0 || pos + len > data.len() {
            break;
        }
        let rec = &data[pos + sp + 1..pos + len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(val) = rec.strip_prefix(b"path=") {
            return Some(String::from_utf8_lossy(val).into_owned());
        }
        pos += len;
    }
    None
}

fn safe_strip_first(raw: &str) -> Result<Option<PathBuf>, String> {
    let mut comps = Path::new(raw).components();
    let _first = comps.next(); // strip top-level "<crate>-<version>/"
    let mut out = PathBuf::new();
    for c in comps {
        match c {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            _ => return Err(format!("unsafe path in crate archive: {raw}")),
        }
    }
    if out.as_os_str().is_empty() {
        Ok(None)
    } else {
        Ok(Some(out))
    }
}

/// Reusable streaming `.crate` (`.tar.gz`) extractor for worker threads.
/// Reuses the zlib inflate state, input/output buffers, and directory cache
/// across crates to avoid repeated large allocations and redundant `mkdir` syscalls.
pub struct CrateExtractor {
    strm: ZStreamGuard,
    raw_buf: Vec<u8>,
    inflate_buf: Vec<u8>,
    meta_buf: Vec<u8>,
    dirs_created: HashSet<PathBuf>,
}

fn ensure_dir(dest: &Path, rel_dir: &Path, dirs_created: &mut HashSet<PathBuf>) -> Result<(), String> {
    if rel_dir.as_os_str().is_empty() || dirs_created.contains(rel_dir) {
        return Ok(());
    }
    let full = dest.join(rel_dir);
    fs::create_dir_all(&full).map_err(|e| format!("mkdir {}: {e}", full.display()))?;
    let mut cur = rel_dir;
    while !cur.as_os_str().is_empty() {
        if !dirs_created.insert(cur.to_path_buf()) {
            break;
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    Ok(())
}

impl CrateExtractor {
    pub fn new() -> Result<Self, String> {
        Ok(Self {
            strm: ZStreamGuard::new()?,
            raw_buf: Vec::new(),
            inflate_buf: vec![0u8; 256 * 1024],
            meta_buf: Vec::new(),
            dirs_created: HashSet::new(),
        })
    }

    pub fn extract_crate(
        &mut self,
        archive: &Path,
        dest: &Path,
        compute_hashes: bool,
    ) -> Result<BTreeMap<String, String>, String> {
        self.raw_buf.clear();
        File::open(archive)
            .and_then(|mut f| f.read_to_end(&mut self.raw_buf))
            .map_err(|e| format!("reading {}: {e}", archive.display()))?;
        fs::create_dir_all(dest).map_err(|e| format!("mkdir {}: {e}", dest.display()))?;
        self.dirs_created.clear();

        let is_gzip = self.raw_buf.starts_with(&[0x1f, 0x8b]);
        let mut src = if is_gzip {
            StreamSource::gzip(&mut self.strm, &self.raw_buf, &mut self.inflate_buf)?
        } else {
            StreamSource::raw(&self.raw_buf, &mut self.inflate_buf)
        };

        let mut hashes = BTreeMap::new();
        let mut next_long_name: Option<String> = None;
        let mut hdr = [0u8; 512];

        while src.read_header(&mut hdr)? {
            if hdr[0] == 0 && hdr == [0u8; 512] {
                break;
            }
            let size = parse_octal(&hdr[124..136])? as usize;
            let mode = parse_octal(&hdr[100..108]).unwrap_or(0o644) as u32;
            let typeflag = hdr[156];
            let pad = (512 - (size % 512)) % 512;

            match typeflag {
                b'L' => {
                    src.read_exact_vec(size, &mut self.meta_buf)?;
                    src.skip(pad)?;
                    next_long_name = Some(cstr_trim(&self.meta_buf).into_owned());
                    continue;
                }
                b'x' => {
                    src.read_exact_vec(size, &mut self.meta_buf)?;
                    src.skip(pad)?;
                    if let Some(p) = parse_pax_path(&self.meta_buf) {
                        next_long_name = Some(p);
                    }
                    continue;
                }
                b'g' => {
                    src.skip(size + pad)?;
                    continue;
                }
                _ => {}
            }

            let name: Cow<'_, str> = if let Some(n) = next_long_name.take() {
                Cow::Owned(n)
            } else {
                let base = cstr_trim(&hdr[0..100]);
                if hdr[345] == 0 {
                    base
                } else {
                    let prefix = cstr_trim(&hdr[345..500]);
                    if prefix.is_empty() {
                        base
                    } else {
                        Cow::Owned(format!("{prefix}/{base}"))
                    }
                }
            };

            let Some(rel) = safe_strip_first(&name)? else {
                src.skip(size + pad)?;
                continue;
            };
            match typeflag {
                b'5' => {
                    src.skip(size + pad)?;
                    ensure_dir(dest, &rel, &mut self.dirs_created)?;
                }
                b'0' | 0 => {
                    if let Some(parent) = rel.parent() {
                        ensure_dir(dest, parent, &mut self.dirs_created)?;
                    }
                    let target = dest.join(&rel);
                    let mut file = File::create(&target)
                        .map_err(|e| format!("create {}: {e}", target.display()))?;
                    if compute_hashes {
                        let mut hasher = Sha256::new();
                        src.copy_to_file(size, &mut file, Some(&mut hasher))
                            .map_err(|e| format!("write {}: {e}", target.display()))?;
                        let rel_str = rel
                            .to_str()
                            .ok_or_else(|| format!("non-utf8 path: {}", rel.display()))?
                            .to_owned();
                        hashes.insert(rel_str, hex_lower(&hasher.finalize()));
                    } else {
                        src.copy_to_file(size, &mut file, None)
                            .map_err(|e| format!("write {}: {e}", target.display()))?;
                    }
                    src.skip(pad)?;
                    if mode & 0o111 != 0 {
                        let _ =
                            fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o777));
                    }
                }
                b'2' => {
                    src.skip(size + pad)?;
                    let link_target = cstr_trim(&hdr[157..257]);
                    if let Some(parent) = rel.parent() {
                        ensure_dir(dest, parent, &mut self.dirs_created)?;
                    }
                    let target = dest.join(&rel);
                    let _ = std::os::unix::fs::symlink(link_target.as_ref(), &target);
                }
                _ => {
                    src.skip(size + pad)?;
                }
            }
        }
        Ok(hashes)
    }
}

/// Extract a `.crate` (`.tar.gz`) archive into `dest`, stripping the leading
/// `<name>-<version>/` component. If `compute_hashes` is true, returns a map of
/// relative file paths to SHA-256 hex digests (for `.cargo-checksum.json`).
pub fn extract_crate(
    archive: &Path,
    dest: &Path,
    compute_hashes: bool,
) -> Result<BTreeMap<String, String>, String> {
    CrateExtractor::new()?.extract_crate(archive, dest, compute_hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_entry(name: &str, typeflag: u8, mode: u32, data: &[u8]) -> Vec<u8> {
        let mut hdr = [0u8; 512];
        hdr[..name.len()].copy_from_slice(name.as_bytes());
        let mode_s = format!("{mode:07o}\0");
        hdr[100..108].copy_from_slice(mode_s.as_bytes());
        let size_s = format!("{:011o}\0", data.len());
        hdr[124..136].copy_from_slice(size_s.as_bytes());
        hdr[156] = typeflag;
        let mut out = hdr.to_vec();
        out.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        out.resize(out.len() + pad, 0);
        out
    }

    #[test]
    fn streaming_extractor_reuses_state_and_handles_long_names() {
        let base = std::env::temp_dir().join(format!("drvrust-tar-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let mut tar1 = Vec::new();
        tar1.extend(tar_entry("foo-1.0/src/lib.rs", b'0', 0o644, b"pub fn a() {}\n"));
        tar1.extend(tar_entry("foo-1.0/bin/run.sh", b'0', 0o755, b"#!/bin/sh\n"));
        let long_path = format!("foo-1.0/{}/deep.txt", "sub/".repeat(28));
        tar1.extend(tar_entry("././@LongLink", b'L', 0o644, long_path.as_bytes()));
        tar1.extend(tar_entry("truncated", b'0', 0o644, b"deep"));
        tar1.resize(tar1.len() + 1024, 0);
        let a1 = base.join("a1.tar");
        fs::write(&a1, &tar1).unwrap();

        let mut tar2 = Vec::new();
        let pax_path = "bar-2.0/nested/pax.txt";
        let pax_rec = format!("path={pax_path}\n");
        let pax_len = pax_rec.len() + 2 + (pax_rec.len() + 2).to_string().len() - 1;
        let pax_data = format!("{pax_len} {pax_rec}");
        tar2.extend(tar_entry("pax", b'x', 0o644, pax_data.as_bytes()));
        tar2.extend(tar_entry("ignored", b'0', 0o644, b"pax-content"));
        tar2.resize(tar2.len() + 1024, 0);
        let a2 = base.join("a2.tar");
        fs::write(&a2, &tar2).unwrap();

        let mut ext = CrateExtractor::new().unwrap();
        let d1 = base.join("out1");
        let h1 = ext.extract_crate(&a1, &d1, true).unwrap();
        assert_eq!(h1.len(), 3);
        assert_eq!(fs::read_to_string(d1.join("src/lib.rs")).unwrap(), "pub fn a() {}\n");
        assert_eq!(
            fs::metadata(d1.join("bin/run.sh")).unwrap().permissions().mode() & 0o111,
            0o111
        );
        assert_eq!(
            fs::read_to_string(d1.join(format!("{}deep.txt", "sub/".repeat(28)))).unwrap(),
            "deep"
        );

        let d2 = base.join("out2");
        let h2 = ext.extract_crate(&a2, &d2, false).unwrap();
        assert!(h2.is_empty());
        assert_eq!(fs::read_to_string(d2.join("nested/pax.txt")).unwrap(), "pax-content");

        let _ = fs::remove_dir_all(&base);
    }
}
