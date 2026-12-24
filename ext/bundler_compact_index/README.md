# bundler_compact_index

Optional Rust accelerator for RubyGems' compact index parser, used by Bundler's
dependency resolution. It is wired in through
`lib/rubygems/compact_index_client/parser.rb` and every call site keeps the
pure Ruby implementation as a fallback.

## What is accelerated

- Parsing compact index `info/<gem>` files into the rows consumed by
  `Bundler::Fetcher#specs` (`BundlerCompactIndex.parse_info`).
- Scanning the `versions` file for the per-gem info checksums that
  `Gem::CompactIndexClient` needs on the resolution path. Checksums stay in
  Rust; Bundler no longer materializes a Ruby hash with one entry per gem.
- Materializing `versions_by_name` on demand, in file order.

## Build

    bin/rake rust:build

The loader looks for the compiled extension in `ext/bundler_compact_index/target/release/`
during development, or `require "bundler_compact_index"` when installed as a
gem extension. Set `RUBYGEMS_NO_COMPACT_INDEX_NATIVE=1` to force the Ruby path.

## Measured on Ruby 4.0.10, macOS arm64, rubygems.org cache

All benchmarks use the production release build (`opt-level = 3`, LTO, one
codegen unit, `panic = "abort"`, debuginfo stripped). The extension is built
before timing; gem extension compilation is excluded from both sides with
`BUNDLE_NO_BUILD_EXTENSION=true`.

Fixtures: `versions` 25.5 MB / 200,536 gems, 332 `info/*` files / 23,071 rows.

Parser microbenchmark, warmed, 5 processes x 5 passes, `available?` + `info`
for all 332 gems:

| Run median | Native | Ruby |
| --- | --- | --- |
| 1 | 69.8 ms | 219.8 ms |
| 2 | 66.4 ms | 218.2 ms |
| 3 | 69.2 ms | 245.2 ms |
| 4 | 68.8 ms | 218.0 ms |
| 5 | 67.6 ms | 217.0 ms |

Full `Parser#versions` materialization: 1,168 ms -> 602 ms (single-run, 25.5 MB).
Warm `bundle lock --update` on a 419-line lockfile (4 interleaved rounds):
native user 0.97-1.01 s / wall 1.75-1.94 s, Ruby user 1.15-1.20 s / wall
1.91-2.05 s.

## Parallel gem downloads

`BundlerCompactIndex.download_many([[url, path], ...], concurrency)` runs a Rust
thread pool over `ureq`/rustls, writes each gem atomically, and releases the
GVL while downloading. Bundler uses it as a best-effort prefetch before
`ParallelInstaller` workers start, enabled with `BUNDLE_RUST_DOWNLOADER=true`
(setting `rust_downloader`). Failed prefetches are ignored and the normal
download path retries them; installed/default gems, local mode, and source
URIs with credentials are skipped.

Cold `bundle install` on 88 gems / 22.6 MB (`--jobs 8`, fresh gem path, shared
compact-index cache, 5 interleaved rounds, build excluded):

| Mode | Wall median (runs) | User median | Sys median |
| --- | --- | --- | --- |
| Ruby baseline | 9.83 s (7.84-14.83) | 1.94 s | 2.20 s |
| Rust parser + prefetch | 11.25 s (8.78-17.40) | 1.55 s | 2.75 s |

Parser-only cold install (3 rounds, no prefetch): user 1.66-1.74 s vs
1.94-1.95 s baseline; sys unchanged (~2.14 vs 2.20 s). Cold wall time is
network-bound and noisy; prefetching all gems before install also removes the
overlap between downloading and installing that `ParallelInstaller` normally
provides, and it raised sys CPU. The parser extension is the clear cold-install
win; the batch prefetch downloader is not a reliable wall-time win.

`bundle update --jobs 8` on the installed bundle (5 interleaved rounds; no gem
downloads happened, so this measures resolution + compact-index parsing):

| Mode | Wall median (runs) | User median | Sys median |
| --- | --- | --- | --- |
| Ruby baseline | 2.08 s (1.96-2.27) | 1.21 s | 0.19 s |
| Rust parser | 1.82 s (1.77-2.01) | 0.98 s | 0.18 s |

Bundler already downloads gem files in parallel: on the same fixture
`--jobs 1` takes ~25-27 s while `--jobs 8` takes ~8-13 s. A direct downloader
comparison (Rust `ureq` vs Ruby `Net::HTTP` worker threads, 3 interleaved
rounds, fresh dirs) had median 4.48 s (Rust, c=16) vs 3.66 s (Ruby, c=16):
ureq 2 is HTTP/1.1, and the existing Ruby parallel downloader already
saturates the link. rubygems.org supports HTTP/2, so a hyper/reqwest HTTP/2
transport or curl-multi backend is the next thing to try if download wall time
matters more than the parser CPU win.

## Packaging notes

The extension is deliberately optional: loading falls back to Ruby when the
`.bundle` is absent. Shipping it as a default part of the gem would require
either precompiled per-platform gems or making a Cargo build step mandatory,
which RubyGems currently treats as a hard install failure when Cargo is not
available.
