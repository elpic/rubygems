# bundler_compact_index

Optional Rust accelerator for RubyGems' compact index parser, used by Bundler's
dependency resolution. It is wired in through
`lib/rubygems/compact_index_client/parser.rb` and every call site keeps the
pure Ruby implementation as a fallback.

## What is accelerated

- Parsing compact index `info/<gem>` files into the rows consumed by
  `Bundler::Fetcher#specs` (`BundlerCompactIndex.parse_info`).
- Scanning the `versions` file for the per-gem info checksums that
  `Gem::CompactIndexClient` needs on the resolution path. Checksums live in a
  flat open-addressed table of offsets into the source string, so Bundler no
  longer materializes a Ruby hash with one String pair per gem.
- Materializing `versions_by_name` on demand, in file order.

Implementation details:

- `memchr` for the 25 MB versions scan; the source string is referenced with
  GC mark/compact support instead of copied.
- Dependency names, requirement constraints, versions, platforms and known
  metadata keys are interned as frozen Ruby strings (same idea as Ruby's `-str`
  for dependency names), capped at 65,536 pinned strings so a long-lived process
  cannot grow the pinned set without bound.
- Splitting uses allocation-free slice helpers that mirror Ruby's `split`
  semantics for the compact index formats.

## Build

    bin/rake rust:build

The loader looks for the compiled extension in
`ext/bundler_compact_index/target/release/` during development, or
`require "bundler_compact_index"` when installed as a gem extension. Set
`RUBYGEMS_NO_COMPACT_INDEX_NATIVE=1` to force the Ruby path.

## Benchmarks

All benchmarks use the production release build (`opt-level = 3`, LTO, one
codegen unit, `panic = "abort"`, debuginfo stripped; 347 KB `.bundle`). The
extension is built before timing; gem extension compilation is excluded from
both sides with `BUNDLE_NO_BUILD_EXTENSION=true`.

Fixtures: `versions` 25.5 MB / 200,536 gems, 332 `info/*` files / 23,071 rows.

Parser microbenchmark, warmed, 5 processes x 5 passes, `available?` + `info`
for all 332 gems:

| Process median | Native | Ruby |
| --- | --- | --- |
| 1 | 42.7 ms | 218.7 ms |
| 2 | 43.7 ms | 219.8 ms |
| 3 | 42.9 ms | 221.0 ms |
| 4 | 41.9 ms | 220.7 ms |
| 5 | 44.7 ms | 221.7 ms |

Full `Parser#versions` materialization: 1,168 ms -> 602 ms (single-run, 25.5 MB;
unchanged because it is dominated by creating 2M Ruby strings).

`bundle update --jobs 8` on the installed bundle (5 interleaved rounds; no gem
downloads happened, so this measures resolution + compact-index parsing):

| Mode | Wall median (runs) | User median | Sys median |
| --- | --- | --- | --- |
| Ruby baseline | 2.14 s (2.07-2.46) | 1.26 s | 0.21 s |
| Rust parser | 1.92 s (1.87-2.03) | 1.00 s | 0.19 s |

Cold `bundle install --jobs 8` on 88 gems / 22.6 MB (fresh gem path, shared
compact-index cache, 4 interleaved rounds, build excluded):

| Mode | Wall median (runs) | User median | Sys median |
| --- | --- | --- | --- |
| Ruby baseline | 11.44 s (9.02-15.47) | 1.87 s | 2.07 s |
| Rust parser | 12.75 s (11.13-16.48) | 1.61 s | 2.00 s |

Cold-install wall time is network-bound and noisy in both directions; the
reliable cold-install win is ~0.26 s less user CPU (~14%).

## Parallel gem downloads (tested, not shipped)

A parallel Rust downloader (`ureq`/rustls) was prototyped and measured, then
removed. Bundler's `ParallelInstaller` already downloads in parallel and
overlaps downloads with installs. A batch prefetch before workers start lost
that overlap and did not reliably improve cold-install wall time; direct Rust
vs Ruby threaded downloads were both network-bound (median 4.48 s vs 3.66 s at
concurrency 16). Removing it also cut the extension from 1.7 MB to 347 KB.
If download time matters, replace the in-place per-worker transport with an
HTTP/2-capable client rather than adding a separate batch phase.

## Packaging notes

The extension is deliberately optional: loading falls back to Ruby when the
`.bundle` is absent. Shipping it as a default part of the gem would require
either precompiled per-platform gems or making a Cargo build step mandatory,
which RubyGems currently treats as a hard install failure when Cargo is not
available.
