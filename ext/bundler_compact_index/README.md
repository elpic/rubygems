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

Fixtures: `versions` 25.5 MB / 200,536 gems, 332 `info/*` files / 23,071 rows.

| Operation | Ruby | Native |
| --- | --- | --- |
| `Parser#available?` + `info` for all 332 gems | 287 ms | 97 ms |
| Native versions checksum index + 332 checksums | — | 44 ms |
| Full `Parser#versions` materialization | 1,168 ms | 602 ms |

End-to-end warm `bundle lock --update` on a 419-line lockfile (rails, rspec,
sidekiq, pg, puma, webmock, factory_bot, faker, redis, faraday):
Ruby 1.15 s user / 1.84 s wall → native 1.00 s user / 1.73 s wall.
A CPU profile drops from 1,102 to 866 samples; GC is still ~21% and building
`EndpointSpecification` objects from the parsed rows is the next largest block.

## Packaging notes

The extension is deliberately optional: loading falls back to Ruby when the
`.bundle` is absent. Shipping it as a default part of the gem would require
either precompiled per-platform gems or making a Cargo build step mandatory,
which RubyGems currently treats as a hard install failure when Cargo is not
available.
