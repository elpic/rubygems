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
use rustc_hash::FxHashMap;
use std::collections::HashMap;
use std::ffi::{c_char, c_long, c_void};
use std::ptr;
use std::sync::{Mutex, OnceLock};

// ---------------------------------------------------------------------------
// Ruby string helpers
// ---------------------------------------------------------------------------

#[inline]
unsafe fn ruby_bytes<'a>(value: VALUE) -> &'a [u8] {
    let ptr = rb_sys::RSTRING_PTR(value) as *const u8;
    let len = rb_sys::RSTRING_LEN(value) as usize;
    std::slice::from_raw_parts(ptr, len)
}

/// Returns bytes only when the value is a String, mirroring rb_check_string_type
/// without raising; callers fall back gracefully on invalid input.
#[inline]
unsafe fn checked_ruby_bytes<'a>(value: VALUE) -> Option<&'a [u8]> {
    let string = rb_check_string_type(value);
    if string == Qnil as VALUE {
        None
    } else {
        Some(ruby_bytes(string))
    }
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

/// Frozen, globally pinned strings, mirroring Ruby's `-str` (fstring) for
/// dependency names, requirement constraints, versions and platforms.
/// The cache is capped so a long-lived process cannot grow the pinned set
/// without bound across many remote indexes.
const MAX_INTERNED: usize = 65_536;
static INTERNED: OnceLock<Mutex<FxHashMap<Vec<u8>, usize>>> = OnceLock::new();

unsafe fn intern_frozen(bytes: &[u8]) -> VALUE {
    let map = INTERNED.get_or_init(|| Mutex::new(FxHashMap::default()));
    if let Ok(guard) = map.lock() {
        if let Some(&value) = guard.get(bytes) {
            return value as VALUE;
        }
    }
    let value = ruby_str_frozen(bytes);
    if let Ok(mut guard) = map.lock() {
        if guard.len() < MAX_INTERNED {
            // Pin the value so it is never collected or moved; it is reused by future calls.
            rb_gc_register_mark_object(value);
            guard.insert(bytes.to_vec(), value as usize);
        }
    }
    value
}

struct KnownKeys {
    checksum: VALUE,
    created_at: VALUE,
    ruby: VALUE,
    rubygems: VALUE,
    platform: VALUE,
}

static KNOWN_KEYS: OnceLock<KnownKeys> = OnceLock::new();

unsafe fn known_keys() -> &'static KnownKeys {
    KNOWN_KEYS.get_or_init(|| {
        let make = |bytes: &[u8]| {
            let value = ruby_str_frozen(bytes);
            rb_gc_register_mark_object(value);
            value
        };
        KnownKeys {
            checksum: make(b"checksum"),
            created_at: make(b"created_at"),
            ruby: make(b"ruby"),
            rubygems: make(b"rubygems"),
            platform: make(b"platform"),
        }
    })
}

#[inline]
unsafe fn intern_metadata_key(bytes: &[u8]) -> VALUE {
    let keys = known_keys();
    match bytes {
        b"checksum" => keys.checksum,
        b"created_at" => keys.created_at,
        b"ruby" => keys.ruby,
        b"rubygems" => keys.rubygems,
        b"platform" => keys.platform,
        _ => intern_frozen(bytes),
    }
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

/// Mirrors `String#split(" ", 2)` without allocating. Returns `(first, rest)`.
#[inline]
fn split_ws2(s: &[u8]) -> (Option<&[u8]>, Option<&[u8]>) {
    let n = s.len();
    let mut i = 0;
    while i < n && ruby_whitespace(s[i]) {
        i += 1;
    }
    if i >= n {
        return (None, None);
    }
    let start = i;
    while i < n && !ruby_whitespace(s[i]) {
        i += 1;
    }
    let first = &s[start..i];
    let sep_start = i;
    while i < n && ruby_whitespace(s[i]) {
        i += 1;
    }
    let rest = if i < n {
        Some(&s[i..])
    } else if i > sep_start {
        Some(b"".as_slice())
    } else {
        None
    };
    (Some(first), rest)
}

/// Mirrors `String#split(sep, 2)` without allocating. Empty input yields no fields.
#[inline]
fn split_once(s: &[u8], sep: u8) -> (Option<&[u8]>, Option<&[u8]>) {
    if s.is_empty() {
        return (None, None);
    }
    match s.iter().position(|&byte| byte == sep) {
        Some(index) => (Some(&s[..index]), Some(&s[index + 1..])),
        None => (Some(s), None),
    }
}

/// Visits `String#split(sep)` fields without allocating, dropping trailing empties.
#[inline]
fn for_each_field<'a, F: FnMut(&'a [u8])>(s: &'a [u8], sep: u8, mut visit: F) {
    if s.is_empty() {
        return;
    }
    let mut pending_empty = 0usize;
    let mut start = 0usize;
    for index in 0..=s.len() {
        if index == s.len() || s[index] == sep {
            let field = &s[start..index];
            if field.is_empty() {
                pending_empty += 1;
            } else {
                for _ in 0..pending_empty {
                    visit(b"");
                }
                pending_empty = 0;
                visit(field);
            }
            start = index + 1;
        }
    }
}

#[inline]
fn hash_bytes(bytes: &[u8]) -> u64 {
    // FNV-1a is plenty for short gem names and avoids a dependency.
    let mut hash = 0xcbf29ce484222325u64;
    for &byte in bytes {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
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

unsafe fn parse_dependency(token: &[u8], intern_values: bool) -> VALUE {
    let (name, requirement_list) = split_once(token, b':');
    let array = rb_ary_new_capa(2);

    if let Some(name) = name {
        let value = if intern_values {
            intern_frozen(name)
        } else {
            intern_metadata_key(name)
        };
        rb_ary_push(array, value);
    }

    if let Some(requirement_list) = requirement_list {
        let capacity = requirement_list.iter().filter(|&&byte| byte == b'&').count() + 1;
        let req_array = rb_ary_new_capa(capacity as c_long);
        for_each_field(requirement_list, b'&', |requirement| {
            let value = if intern_values {
                intern_frozen(requirement)
            } else {
                ruby_str(requirement)
            };
            rb_ary_push(req_array, value);
        });
        rb_ary_push(array, req_array);
    }

    array
}

unsafe fn parse_dependency_list(value: &[u8], intern_values: bool) -> VALUE {
    let capacity = value.iter().filter(|&&byte| byte == b',').count() + 1;
    let array = rb_ary_new_capa(capacity as c_long);
    for_each_field(value, b',', |item| {
        rb_ary_push(array, parse_dependency(item, intern_values));
    });
    array
}

unsafe fn parse_info_row(name: VALUE, line: &[u8]) -> VALUE {
    let (version_and_platform, rest) = split_ws2(line);
    let version_and_platform = version_and_platform.unwrap_or(b"");

    let (version, platform): (VALUE, VALUE) = if version_and_platform.is_empty() {
        (Qnil as VALUE, Qnil as VALUE)
    } else {
        match version_and_platform.iter().position(|&byte| byte == b'-') {
            Some(index) => (
                intern_frozen(&version_and_platform[..index]),
                intern_frozen(&version_and_platform[index + 1..]),
            ),
            None => (intern_frozen(version_and_platform), Qnil as VALUE),
        }
    };

    let dependencies: VALUE;
    let requirements: VALUE;
    match rest {
        Some(rest) if !rest.is_empty() => {
            let (deps, reqs) = split_once(rest, b'|');
            dependencies = match deps {
                Some(deps) => parse_dependency_list(deps, true),
                None => rb_ary_new(),
            };
            requirements = match reqs {
                Some(reqs) => parse_dependency_list(reqs, false),
                None => rb_ary_new(),
            };
        }
        _ => {
            dependencies = rb_ary_new();
            requirements = rb_ary_new();
        }
    }

    let values = [name, version, platform, dependencies, requirements];
    rb_ary_new_from_values(5, values.as_ptr())
}

unsafe extern "C" fn native_parse_info(_module: VALUE, data: VALUE, name: VALUE) -> VALUE {
    let Some(bytes) = checked_ruby_bytes(data) else {
        return rb_ary_new();
    };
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

#[derive(Clone, Copy)]
struct ChecksumEntry {
    name_start: u32,
    name_end: u32,
    checksum_start: u32,
    checksum_end: u32,
}

/// Flat open-addressed checksum table indexing into the owned versions data.
/// Avoids allocating one String pair per gem in the versions file.
struct ChecksumTable {
    entries: Vec<ChecksumEntry>,
    slots: Vec<u32>,
}

impl ChecksumTable {
    fn parse(data: &[u8]) -> Self {
        let start_offset = lines_start_offset(data);
        let mut entries: Vec<ChecksumEntry> = Vec::with_capacity(data.len() / 128);
        if data.len() <= u32::MAX as usize {
            for line_range in data[start_offset..].split(|&byte| byte == b'\n') {
                // Mirrors `Parser#parse_version_checksum`.
                let Some(name_end) = memchr::memchr(b' ', line_range) else {
                    continue;
                };
                let Some(checksum_offset) = memchr::memchr(b' ', &line_range[name_end + 1..]) else {
                    continue;
                };
                let line_start = line_range.as_ptr() as usize - data.as_ptr() as usize;
                let line_end = line_start + line_range.len();
                let checksum_start = name_end + 1 + checksum_offset + 1;
                entries.push(ChecksumEntry {
                    name_start: line_start as u32,
                    name_end: (line_start + name_end) as u32,
                    checksum_start: (line_start + checksum_start) as u32,
                    checksum_end: line_end as u32,
                });
            }
        }

        let capacity = if entries.is_empty() {
            0
        } else {
            (entries.len() * 2).next_power_of_two()
        };
        let mut slots = vec![u32::MAX; capacity];
        if capacity > 0 {
            let mask = capacity - 1;
            for (index, entry) in entries.iter().enumerate() {
                let name = &data[entry.name_start as usize..entry.name_end as usize];
                let mut slot = (hash_bytes(name) as usize) & mask;
                loop {
                    let current = slots[slot];
                    if current == u32::MAX {
                        slots[slot] = index as u32;
                        break;
                    }
                    let existing = entries[current as usize];
                    let existing_name = &data[existing.name_start as usize..existing.name_end as usize];
                    if existing_name == name {
                        // Ruby Hash#[]= keeps the last checksum for a gem name.
                        slots[slot] = index as u32;
                        break;
                    }
                    slot = (slot + 1) & mask;
                }
            }
        }

        ChecksumTable { entries, slots }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[inline]
    fn checksum<'a>(&self, data: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
        if self.slots.is_empty() {
            return None;
        }
        let mask = self.slots.len() - 1;
        let mut slot = (hash_bytes(name) as usize) & mask;
        loop {
            let index = self.slots[slot];
            if index == u32::MAX {
                return None;
            }
            let entry = self.entries[index as usize];
            let entry_name = &data[entry.name_start as usize..entry.name_end as usize];
            if entry_name == name {
                return Some(&data[entry.checksum_start as usize..entry.checksum_end as usize]);
            }
            slot = (slot + 1) & mask;
        }
    }

    fn size(&self) -> usize {
        self.entries.capacity() * std::mem::size_of::<ChecksumEntry>()
            + self.slots.capacity() * std::mem::size_of::<u32>()
    }
}

/// Byte offset of the first line after the first `---` separator, or 0 when
/// there is no separator. Mirrors the header handling in `Parser#lines`.
fn lines_start_offset(data: &[u8]) -> usize {
    let mut line_start = 0usize;
    while line_start < data.len() {
        let mut line_end = line_start;
        while line_end < data.len() && data[line_end] != b'\n' {
            line_end += 1;
        }
        if line_end - line_start == 3 && &data[line_start..line_end] == b"---" {
            return (line_end + 1).min(data.len());
        }
        line_start = line_end + 1;
    }
    0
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
    source: VALUE,
    checksums: ChecksumTable,
    versions: Option<VersionMap>,
}

unsafe extern "C" fn versions_free(data: *mut c_void) {
    if !data.is_null() {
        drop(Box::from_raw(data as *mut VersionsIndex));
    }
}

unsafe extern "C" fn versions_mark(data: *mut c_void) {
    if !data.is_null() {
        let index = &*(data as *const VersionsIndex);
        rb_gc_mark_movable(index.source);
    }
}

unsafe extern "C" fn versions_compact(data: *mut c_void) {
    if !data.is_null() {
        let index = &mut *(data as *mut VersionsIndex);
        index.source = rb_gc_location(index.source);
    }
}

unsafe extern "C" fn versions_size(data: *const c_void) -> u64 {
    if data.is_null() {
        return 0;
    }
    let index = &*(data as *const VersionsIndex);
    (std::mem::size_of::<VersionsIndex>() + index.checksums.size()) as u64
}

struct SyncDataType(rb_data_type_t);
unsafe impl Sync for SyncDataType {}

static VERSIONS_TYPE_NAME: &[u8] = b"BundlerCompactIndex::VersionsIndex\0";

static VERSIONS_TYPE: SyncDataType = SyncDataType(rb_data_type_t {
    wrap_struct_name: VERSIONS_TYPE_NAME.as_ptr() as *const c_char,
    function: rb_data_type_struct__bindgen_ty_1 {
        dmark: Some(versions_mark),
        dfree: Some(versions_free),
        dsize: Some(versions_size),
        dcompact: Some(versions_compact),
        reserved: [ptr::null_mut()],
    },
    parent: ptr::null(),
    data: ptr::null_mut(),
    flags: 0,
});

unsafe extern "C" fn versions_alloc(klass: VALUE) -> VALUE {
    let index = Box::new(VersionsIndex {
        source: Qnil as VALUE,
        checksums: ChecksumTable {
            entries: Vec::new(),
            slots: Vec::new(),
        },
        versions: None,
    });
    rb_data_typed_object_wrap(klass, Box::into_raw(index) as *mut c_void, &VERSIONS_TYPE.0)
}

unsafe extern "C" fn native_versions_parse(klass: VALUE, data: VALUE) -> VALUE {
    let Some(bytes) = checked_ruby_bytes(data) else {
        return Qnil as VALUE;
    };
    // Parsing checksums is pure Rust, so the source string cannot move yet.
    let checksums = ChecksumTable::parse(bytes);
    let index = Box::new(VersionsIndex {
        source: data,
        checksums,
        versions: None,
    });
    let raw = Box::into_raw(index);
    // Keep `source` updated if compaction runs while the typed data is being allocated.
    let source_ptr = &mut (*raw).source as *mut VALUE;
    rb_gc_register_address(source_ptr);
    let object = rb_data_typed_object_wrap(klass, raw as *mut c_void, &VERSIONS_TYPE.0);
    rb_gc_unregister_address(source_ptr);
    object
}

unsafe extern "C" fn versions_checksum(self_value: VALUE, name: VALUE) -> VALUE {
    let index = &*(rb_check_typeddata(self_value, &VERSIONS_TYPE.0) as *const VersionsIndex);
    let Some(key) = checked_ruby_bytes(name) else {
        return Qnil as VALUE;
    };
    let Some(data) = checked_ruby_bytes(index.source) else {
        return Qnil as VALUE;
    };
    match index.checksums.checksum(data, key) {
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
    let data = ruby_bytes(index.source);
    if index.versions.is_none() {
        index.versions = Some(parse_versions(data));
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
