//! Native accelerators for RubyGems' compact index client.
//!
//! Exposes `BundlerCompactIndex`:
//!   - `BundlerCompactIndex.parse_info(data, name)` -> Array of info rows
//!   - `BundlerCompactIndex::VersionsIndex.parse(data)` -> native index object
//!
//! `VersionsIndex` keeps the parsed info checksums in Rust so Bundler never has
//! to materialize a Ruby hash with one entry per gem in the versions index.
//! The full versions-by-name listing is only materialized on demand.

use rb_sys::*;
use std::collections::HashMap;
use std::ffi::{c_char, c_long, c_void};
use std::ptr;
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// ---------------------------------------------------------------------------
// Ruby string helpers
// ---------------------------------------------------------------------------

#[inline]
unsafe fn ruby_bytes<'a>(value: VALUE) -> &'a [u8] {
    let ptr = rb_sys::RSTRING_PTR(value) as *const u8;
    let len = rb_sys::RSTRING_LEN(value) as usize;
    std::slice::from_raw_parts(ptr, len)
}

#[inline]
unsafe fn ruby_str(bytes: &[u8]) -> VALUE {
    rb_utf8_str_new(bytes.as_ptr() as *const c_char, bytes.len() as c_long)
}

#[inline]
unsafe fn ruby_str_frozen(bytes: &[u8]) -> VALUE {
    let s = ruby_str(bytes);
    rb_obj_freeze(s);
    s
}

/// Frozen, globally pinned strings, mirroring Ruby's `-str` (fstring) used for
/// dependency names. Distinct gem names are a small, bounded set.
static INTERNED: OnceLock<Mutex<HashMap<Vec<u8>, usize>>> = OnceLock::new();

unsafe fn intern_frozen(bytes: &[u8]) -> VALUE {
    let map = INTERNED.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = map.lock() {
        if let Some(&value) = guard.get(bytes) {
            return value as VALUE;
        }
    }
    let value = ruby_str_frozen(bytes);
    // Pin the value so it is never collected or moved; it is reused by future calls.
    rb_gc_register_mark_object(value);
    if let Ok(mut guard) = map.lock() {
        guard.insert(bytes.to_vec(), value as usize);
    }
    value
}

// ---------------------------------------------------------------------------
// Parsing helpers mirroring the Ruby parser byte-for-byte
// ---------------------------------------------------------------------------

#[inline]
fn ruby_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Mirrors `String#split(" ", limit)` (awk-style whitespace splitting).
fn split_whitespace_limit<'a>(s: &'a [u8], limit: usize) -> Vec<&'a [u8]> {
    let mut out = Vec::new();
    let n = s.len();
    let mut i = 0;
    while i < n && ruby_whitespace(s[i]) {
        i += 1;
    }
    while i < n && out.len() + 1 < limit {
        let start = i;
        while i < n && !ruby_whitespace(s[i]) {
            i += 1;
        }
        out.push(&s[start..i]);
        while i < n && ruby_whitespace(s[i]) {
            i += 1;
        }
    }
    if i < n && out.len() < limit {
        out.push(&s[i..]);
    } else if out.len() == limit - 1 && i >= n && n > 0 && ruby_whitespace(s[n - 1]) {
        // Ruby keeps a trailing empty remainder when the separator ran to the end.
        // e.g. "a  b  ".split(" ", 3) => ["a", "b", ""]
        if out.len() < limit && !out.is_empty() {
            out.push(b"");
        }
    }
    out
}

/// Mirrors `String#split(sep, limit)` for a single-byte separator.
/// `limit == None` removes trailing empty fields like Ruby's default split.
fn split_char_limit<'a>(s: &'a [u8], sep: u8, limit: Option<usize>) -> Vec<&'a [u8]> {
    if s.is_empty() {
        return Vec::new();
    }
    match limit {
        Some(limit) => {
            if limit == 0 {
                return Vec::new();
            }
            let mut out = Vec::new();
            let mut start = 0;
            let mut i = 0;
            while i < s.len() && out.len() + 1 < limit {
                if s[i] == sep {
                    out.push(&s[start..i]);
                    start = i + 1;
                }
                i += 1;
            }
            out.push(&s[start..]);
            out
        }
        None => {
            let mut out: Vec<&'a [u8]> = s.split(|&b| b == sep).collect();
            while out.last().is_some_and(|field| field.is_empty()) {
                out.pop();
            }
            out
        }
    }
}

/// Mirrors `Gem::CompactIndexClient::Parser#lines`.
fn ruby_lines(data: &[u8]) -> Vec<&[u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<&[u8]> = data.split(|&b| b == b'\n').collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    if let Some(header) = lines.iter().position(|&line| line == b"---") {
        lines.split_off(header + 1)
    } else {
        lines
    }
}

// ---------------------------------------------------------------------------
// Info file parsing (`Gem::Resolver::APISet::GemParser`)
// ---------------------------------------------------------------------------

unsafe fn parse_dependency(token: &[u8]) -> VALUE {
    let dependency = split_char_limit(token, b':', Some(2));
    let array = rb_ary_new_capa(2);

    if dependency.len() > 1 {
        let requirements = split_char_limit(dependency[dependency.len() - 1], b'&', None);
        let req_array = rb_ary_new_capa(requirements.len() as c_long);
        for req in &requirements {
            rb_ary_push(req_array, ruby_str(req));
        }
        // Replace the last element with the split requirement array.
        rb_ary_push(array, intern_frozen(dependency[0]));
        rb_ary_push(array, req_array);
    } else if let Some(name) = dependency.first() {
        rb_ary_push(array, intern_frozen(name));
    }

    array
}

unsafe fn parse_dependency_list(value: &[u8]) -> VALUE {
    let items = split_char_limit(value, b',', None);
    let array = rb_ary_new_capa(items.len() as c_long);
    for item in &items {
        rb_ary_push(array, parse_dependency(item));
    }
    array
}

unsafe fn parse_info_row(name: VALUE, line: &[u8]) -> VALUE {
    let fields = split_whitespace_limit(line, 2);
    let version_and_platform = fields.first().copied().unwrap_or(b"");
    let rest = fields.get(1).copied();

    let (version, platform): (VALUE, VALUE) = if version_and_platform.is_empty() {
        (Qnil as VALUE, Qnil as VALUE)
    } else {
        match version_and_platform.iter().position(|&b| b == b'-') {
            Some(index) => (
                ruby_str(&version_and_platform[..index]),
                ruby_str(&version_and_platform[index + 1..]),
            ),
            None => (ruby_str(version_and_platform), Qnil as VALUE),
        }
    };

    let dependencies: VALUE;
    let requirements: VALUE;
    match rest {
        Some(rest) if !rest.is_empty() => {
            let pieces = split_char_limit(rest, b'|', Some(2));
            dependencies = match pieces.first() {
                Some(deps) => parse_dependency_list(deps),
                None => rb_ary_new(),
            };
            requirements = match pieces.get(1) {
                Some(reqs) => parse_dependency_list(reqs),
                None => rb_ary_new(),
            };
        }
        _ => {
            dependencies = rb_ary_new();
            requirements = rb_ary_new();
        }
    }

    let row = rb_ary_new_capa(5);
    rb_ary_push(row, name);
    rb_ary_push(row, version);
    rb_ary_push(row, platform);
    rb_ary_push(row, dependencies);
    rb_ary_push(row, requirements);
    row
}

unsafe extern "C" fn native_parse_info(_module: VALUE, data: VALUE, name: VALUE) -> VALUE {
    let bytes = ruby_bytes(data);
    let lines = ruby_lines(bytes);
    let rows = rb_ary_new_capa(lines.len() as c_long);
    for line in lines {
        rb_ary_push(rows, parse_info_row(name, line));
    }
    rows
}

// ---------------------------------------------------------------------------
// Versions file parsing
// ---------------------------------------------------------------------------

fn parse_info_checksums(data: &[u8]) -> HashMap<Vec<u8>, Vec<u8>> {
    let mut checksums = HashMap::new();
    for line in ruby_lines(data) {
        // Mirrors `Parser#parse_version_checksum`.
        let Some(name_end) = line.iter().position(|&b| b == b' ') else {
            continue;
        };
        let Some(checksum_offset) = line[name_end + 1..].iter().position(|&b| b == b' ') else {
            continue;
        };
        let checksum_start = name_end + 1 + checksum_offset + 1;
        let name = &line[..name_end];
        let checksum = &line[checksum_start.min(line.len())..];
        checksums.insert(name.to_vec(), checksum.to_vec());
    }
    checksums
}

type VersionEntry = Vec<Vec<u8>>;

struct VersionMap {
    order: Vec<Vec<u8>>,
    entries: HashMap<Vec<u8>, Vec<VersionEntry>>,
}

impl VersionMap {
    fn new() -> Self {
        VersionMap {
            order: Vec::new(),
            entries: HashMap::new(),
        }
    }

    fn entry(&mut self, name: &[u8]) -> &mut Vec<VersionEntry> {
        if !self.entries.contains_key(name) {
            self.order.push(name.to_vec());
            self.entries.insert(name.to_vec(), Vec::new());
        }
        self.entries.get_mut(name).unwrap()
    }
}

fn parse_versions(data: &[u8]) -> VersionMap {
    let mut versions = VersionMap::new();
    for line in ruby_lines(data) {
        let fields = split_whitespace_limit(line, 3);
        let name = match fields.first() {
            Some(name) => *name,
            None => continue,
        };
        let versions_string = match fields.get(1) {
            Some(value) => *value,
            None => continue,
        };

        let entry = versions.entry(name);
        for raw_version in split_char_limit(versions_string, b',', None) {
            let (delete, version_token) = match raw_version.strip_prefix(b"-") {
                Some(rest) => (true, rest),
                None => (false, raw_version),
            };
            // `version.split("-", 2)` then `.unshift(name)`
            let parts: VersionEntry = if version_token.is_empty() {
                Vec::new()
            } else {
                match version_token.iter().position(|&b| b == b'-') {
                    Some(index) => vec![
                        version_token[..index].to_vec(),
                        version_token[index + 1..].to_vec(),
                    ],
                    None => vec![version_token.to_vec()],
                }
            };

            if delete {
                entry.retain(|existing| *existing != parts);
            } else {
                entry.push(parts);
            }
        }
    }
    versions
}

// ---------------------------------------------------------------------------
// Native VersionsIndex object (TypedData)
// ---------------------------------------------------------------------------

struct VersionsIndex {
    data: Vec<u8>,
    checksums: HashMap<Vec<u8>, Vec<u8>>,
    versions: Option<VersionMap>,
}

unsafe extern "C" fn versions_free(data: *mut c_void) {
    if !data.is_null() {
        drop(Box::from_raw(data as *mut VersionsIndex));
    }
}

unsafe extern "C" fn versions_size(data: *const c_void) -> u64 {
    if data.is_null() {
        return 0;
    }
    let index = &*(data as *const VersionsIndex);
    (std::mem::size_of::<VersionsIndex>()
        + index.data.capacity()
        + index.checksums.capacity() * (std::mem::size_of::<Vec<u8>>() * 2 + 8)) as u64
}

struct SyncDataType(rb_data_type_t);
unsafe impl Sync for SyncDataType {}

static VERSIONS_TYPE_NAME: &[u8] = b"BundlerCompactIndex::VersionsIndex\0";

static VERSIONS_TYPE: SyncDataType = SyncDataType(rb_data_type_t {
    wrap_struct_name: VERSIONS_TYPE_NAME.as_ptr() as *const c_char,
    function: rb_data_type_struct__bindgen_ty_1 {
        dmark: None,
        dfree: Some(versions_free),
        dsize: Some(versions_size),
        dcompact: None,
        reserved: [ptr::null_mut()],
    },
    parent: ptr::null(),
    data: ptr::null_mut(),
    flags: 0,
});

unsafe extern "C" fn versions_alloc(klass: VALUE) -> VALUE {
    let index = Box::new(VersionsIndex {
        data: Vec::new(),
        checksums: HashMap::new(),
        versions: None,
    });
    rb_data_typed_object_wrap(klass, Box::into_raw(index) as *mut c_void, &VERSIONS_TYPE.0)
}

unsafe extern "C" fn native_versions_parse(klass: VALUE, data: VALUE) -> VALUE {
    let bytes = ruby_bytes(data).to_vec();
    let checksums = parse_info_checksums(&bytes);
    let index = Box::new(VersionsIndex {
        data: bytes,
        checksums,
        versions: None,
    });

    rb_data_typed_object_wrap(klass, Box::into_raw(index) as *mut c_void, &VERSIONS_TYPE.0)
}

unsafe extern "C" fn versions_checksum(self_value: VALUE, name: VALUE) -> VALUE {
    let index = &mut *(rb_check_typeddata(self_value, &VERSIONS_TYPE.0) as *mut VersionsIndex);
    let key = ruby_bytes(name);
    match index.checksums.get(key) {
        Some(checksum) => ruby_str(checksum),
        None => Qnil as VALUE,
    }
}

unsafe extern "C" fn versions_has_checksums(self_value: VALUE) -> VALUE {
    let index = &mut *(rb_check_typeddata(self_value, &VERSIONS_TYPE.0) as *mut VersionsIndex);
    if index.checksums.is_empty() {
        Qfalse as VALUE
    } else {
        Qtrue as VALUE
    }
}

unsafe extern "C" fn versions_materialize(self_value: VALUE) -> VALUE {
    let index = &mut *(rb_check_typeddata(self_value, &VERSIONS_TYPE.0) as *mut VersionsIndex);
    if index.versions.is_none() {
        index.versions = Some(parse_versions(&index.data));
    }
    let versions = index.versions.as_ref().unwrap();

    let hash = rb_hash_new();
    for name in &versions.order {
        let entries = &versions.entries[name];
        let key = ruby_str_frozen(name);
        let entry_name = ruby_str(name);
        let list = rb_ary_new_capa(entries.len() as c_long);
        for entry in entries {
            // Ruby builds `[name, version]` or `[name, version, platform]`.
            // A version token without a hyphen yields `[name, version]`; an
            // empty token yields just `[name]` (Ruby's split returns []).
            let parts_count = entry.len();
            if parts_count == 0 {
                let item = rb_ary_new_capa(1);
                rb_ary_push(item, entry_name);
                rb_ary_push(list, item);
            } else {
                let item = rb_ary_new_capa((parts_count + 1) as c_long);
                rb_ary_push(item, entry_name);
                for part in entry {
                    rb_ary_push(item, ruby_str(part));
                }
                rb_ary_push(list, item);
            }
        }
        rb_hash_aset(hash, key, list);
    }
    hash
}


// ---------------------------------------------------------------------------
// Parallel gem downloader
// ---------------------------------------------------------------------------

struct DownloadRequest {
    url: String,
    path: String,
}

struct DownloadOutcome {
    ok: bool,
    error: Option<String>,
}

struct DownloadJob {
    requests: Vec<DownloadRequest>,
    concurrency: usize,
    results: Vec<DownloadOutcome>,
}

fn download_one(agent: &ureq::Agent, request: &DownloadRequest, index: usize) -> DownloadOutcome {
    if request.url.is_empty() || request.path.is_empty() {
        return DownloadOutcome {
            ok: false,
            error: Some("invalid download request".to_string()),
        };
    }

    let path = Path::new(&request.path);
    if path.is_file() {
        return DownloadOutcome { ok: true, error: None };
    }

    if let Some(parent) = path.parent() {
        if let Err(error) = fs::create_dir_all(parent) {
            return DownloadOutcome {
                ok: false,
                error: Some(format!("create cache dir: {error}")),
            };
        }
    }

    let tmp_path = format!("{}.part-{}-{index}", request.path, std::process::id());
    let result = (|| -> Result<(), String> {
        let response = agent
            .get(&request.url)
            .call()
            .map_err(|error| error.to_string())?;
        if response.status() != 200 {
            return Err(format!("HTTP {}", response.status()));
        }
        let mut reader = response.into_reader();
        let mut file = fs::File::create(&tmp_path).map_err(|error| format!("create temp file: {error}"))?;
        std::io::copy(&mut reader, &mut file).map_err(|error| format!("write gem: {error}"))?;
        drop(file);
        fs::rename(&tmp_path, &request.path).map_err(|error| format!("rename gem: {error}"))?;
        Ok(())
    })();

    match result {
        Ok(()) => DownloadOutcome { ok: true, error: None },
        Err(error) => {
            let _ = fs::remove_file(&tmp_path);
            DownloadOutcome {
                ok: false,
                error: Some(error),
            }
        }
    }
}

fn run_downloads(requests: &[DownloadRequest], concurrency: usize) -> Vec<DownloadOutcome> {
    let count = requests.len();
    if count == 0 {
        return Vec::new();
    }

    let agent = Arc::new(
        ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(15))
            .timeout_read(Duration::from_secs(60))
            .timeout_write(Duration::from_secs(30))
            .user_agent("bundler-rust-downloader/0.1")
            .build(),
    );
    let next = Arc::new(AtomicUsize::new(0));
    let results: Arc<Mutex<Vec<Option<DownloadOutcome>>>> =
        Arc::new(Mutex::new((0..count).map(|_| None).collect()));
    let workers = concurrency.max(1).min(count);

    std::thread::scope(|scope| {
        for _ in 0..workers {
            let agent = Arc::clone(&agent);
            let next = Arc::clone(&next);
            let results = Arc::clone(&results);
            scope.spawn(move || loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= count {
                    break;
                }
                let outcome = download_one(&agent, &requests[index], index);
                if let Ok(mut guard) = results.lock() {
                    guard[index] = Some(outcome);
                }
            });
        }
    });

    let mut guard = results.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard
        .drain(..)
        .map(|outcome| {
            outcome.unwrap_or_else(|| DownloadOutcome {
                ok: false,
                error: Some("download did not run".to_string()),
            })
        })
        .collect()
}

unsafe extern "C" fn download_many_without_gvl(data: *mut c_void) -> *mut c_void {
    let job = &mut *(data as *mut DownloadJob);
    job.results = run_downloads(&job.requests, job.concurrency);
    data
}

unsafe extern "C" fn native_download_many(
    _module: VALUE,
    requests_value: VALUE,
    concurrency_value: VALUE,
) -> VALUE {
    let requests_value = rb_check_array_type(requests_value);
    if requests_value == Qnil as VALUE {
        return rb_ary_new();
    }
    let count = rb_sys::RARRAY_LEN(requests_value) as usize;
    let concurrency = rb_num2long(concurrency_value).max(1) as usize;
    let mut requests = Vec::with_capacity(count);
    for index in 0..count {
        let pair = rb_ary_entry(requests_value, index as c_long);
        let url_value = rb_check_string_type(rb_ary_entry(pair, 0));
        let path_value = rb_check_string_type(rb_ary_entry(pair, 1));
        let url = if url_value == Qnil as VALUE {
            Vec::new()
        } else {
            ruby_bytes(url_value).to_vec()
        };
        let path = if path_value == Qnil as VALUE {
            Vec::new()
        } else {
            ruby_bytes(path_value).to_vec()
        };
        requests.push(DownloadRequest {
            url: String::from_utf8_lossy(&url).into_owned(),
            path: String::from_utf8_lossy(&path).into_owned(),
        });
    }

    let mut job = Box::new(DownloadJob {
        requests,
        concurrency,
        results: Vec::new(),
    });
    let data = (&mut *job) as *mut DownloadJob as *mut c_void;
    rb_thread_call_without_gvl(Some(download_many_without_gvl), data, None, ptr::null_mut());

    let results = rb_ary_new_capa(job.requests.len() as c_long);
    for (request, outcome) in job.requests.iter().zip(job.results.iter()) {
        let row = rb_ary_new_capa(4);
        rb_ary_push(row, ruby_str(request.url.as_bytes()));
        rb_ary_push(row, ruby_str(request.path.as_bytes()));
        rb_ary_push(row, if outcome.ok { Qtrue as VALUE } else { Qfalse as VALUE });
        rb_ary_push(
            row,
            match &outcome.error {
                Some(error) => ruby_str(error.as_bytes()),
                None => Qnil as VALUE,
            },
        );
        rb_ary_push(results, row);
    }
    results
}

// ---------------------------------------------------------------------------
// Extension entry point
// ---------------------------------------------------------------------------

#[no_mangle]
pub extern "C" fn Init_bundler_compact_index() {
    unsafe {
        let module = rb_define_module(c"BundlerCompactIndex".as_ptr());
        rb_define_module_function(
            module,
            c"parse_info".as_ptr(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VALUE, VALUE, VALUE) -> VALUE,
                unsafe extern "C" fn() -> VALUE,
            >(native_parse_info)),
            2,
        );

        rb_define_module_function(
            module,
            c"download_many".as_ptr(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VALUE, VALUE, VALUE) -> VALUE,
                unsafe extern "C" fn() -> VALUE,
            >(native_download_many)),
            2,
        );

        let klass = rb_define_class_under(module, c"VersionsIndex".as_ptr(), rb_cObject);
        rb_define_alloc_func(klass, Some(versions_alloc));
        rb_define_singleton_method(
            klass,
            c"parse".as_ptr(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
                unsafe extern "C" fn() -> VALUE,
            >(native_versions_parse)),
            1,
        );
        rb_define_method(
            klass,
            c"checksum".as_ptr(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VALUE, VALUE) -> VALUE,
                unsafe extern "C" fn() -> VALUE,
            >(versions_checksum)),
            1,
        );
        rb_define_method(
            klass,
            c"has_checksums?".as_ptr(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VALUE) -> VALUE,
                unsafe extern "C" fn() -> VALUE,
            >(versions_has_checksums)),
            0,
        );
        rb_define_method(
            klass,
            c"versions".as_ptr(),
            Some(std::mem::transmute::<
                unsafe extern "C" fn(VALUE) -> VALUE,
                unsafe extern "C" fn() -> VALUE,
            >(versions_materialize)),
            0,
        );
    }
}
