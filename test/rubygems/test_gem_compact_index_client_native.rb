# frozen_string_literal: true

require_relative "helper"
require "rubygems/compact_index_client"
require "rubygems/resolver/api_set/gem_parser"

class TestGemCompactIndexClientNative < Gem::TestCase
  def setup
    super
    omit "native compact index extension not built" unless defined?(BundlerCompactIndex)
  end

  def test_parse_info_matches_ruby_parser
    lines = [
      "1.2.0 b:>= 1.0&< 2.0,c:= 0.5|checksum:abc123,ruby:>= 3.0,rubygems:>= 3.3.3,created_at:2026-06-05T10:30:45Z",
      "1.3.0-java |checksum:def456",
      "2.0.0 |",
    ]
    data = "---\n#{lines.join("\n")}\n"

    fast = BundlerCompactIndex.parse_info(data, "a")
    parser = Gem::Resolver::APISet::GemParser.new
    slow = data.split("\n").drop(1).map {|line| parser.parse(line).unshift("a") }

    assert_equal slow, fast
  end

  def test_versions_index_invalid_inputs_and_compaction
    assert_nil BundlerCompactIndex::VersionsIndex.parse(42)
    assert_equal [], BundlerCompactIndex.parse_info(42, "a")
    assert_equal [], BundlerCompactIndex.parse_info("---\n", "a")

    index = BundlerCompactIndex::VersionsIndex.parse("---\na 1.0.0 aaa111\n")
    assert_nil index.checksum(42)
    GC.compact if GC.respond_to?(:compact)
    assert_equal "aaa111", index.checksum("a")
  end

  def test_versions_index_checksums_and_versions
    data = "created_at: 2026-06-10T00:00:00Z\n---\na 1.0.0,1.1.0 aaa111\nb 1.0.0-java bbb222\nb -1.0.0-java bbb333\n"
    index = BundlerCompactIndex::VersionsIndex.parse(data)

    assert_predicate index, :has_checksums?
    assert_equal "aaa111", index.checksum("a")
    assert_nil index.checksum("missing")

    versions = index.versions
    assert_equal [["a", "1.0.0"], ["a", "1.1.0"]], versions["a"]
    assert_empty versions["b"]
  end
end
