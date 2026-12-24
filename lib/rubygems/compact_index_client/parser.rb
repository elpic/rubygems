# frozen_string_literal: true

require "rubygems/resolver/api_set/gem_parser"
require_relative "native"

class Gem::CompactIndexClient
  class Parser
    NATIVE = !!defined?(BundlerCompactIndex)

    # `compact_index` - an object responding to #names, #versions, #info(name, checksum),
    #                   returning the file contents as a string
    def initialize(compact_index)
      @compact_index = compact_index
      @info_checksums = nil
      @versions_by_name = nil
      @available = nil
      @gem_parser = nil
      @native_versions = nil
      @native_versions_loaded = false
    end

    def names
      lines(@compact_index.names)
    end

    def versions
      if NATIVE
        data = @compact_index.versions
        @native_versions_loaded = true
        @native_versions = data && !data.empty? ? BundlerCompactIndex::VersionsIndex.parse(data) : nil
        @versions_by_name = @native_versions ? @native_versions.versions : {}
        @versions_by_name.default_proc = proc {|hash, key| hash[key] = [] }
        return @versions_by_name
      end

      @versions_by_name = Hash.new {|hash, key| hash[key] = [] }
      @info_checksums = {}

      lines(@compact_index.versions).each do |line|
        name, versions_string, checksum = line.split(" ", 3)
        next unless versions_string # see #parse_version_checksum
        @info_checksums[name] = checksum || ""
        versions_string.split(",") do |version|
          delete = version.delete_prefix!("-")
          version = version.split("-", 2).unshift(name)
          if delete
            @versions_by_name[name].delete(version)
          else
            @versions_by_name[name] << version
          end
        end
      end

      @versions_by_name
    end

    def info(name)
      checksum = if NATIVE
        native_versions_index&.checksum(name)
      else
        info_checksums[name]
      end
      parse_info(@compact_index.info(name, checksum), name)
    end

    def parse_info(data, name)
      if NATIVE
        return [] if data.nil? || data.empty?
        return BundlerCompactIndex.parse_info(data, name)
      end

      lines(data).map {|line| gem_parser.parse(line).unshift(name) }
    end

    def available?
      return @available unless @available.nil?
      @available = if NATIVE
        !!(native_versions_index&.has_checksums?)
      else
        !info_checksums.empty?
      end
    end

    private

    def native_versions_index
      return @native_versions if @native_versions_loaded
      @native_versions_loaded = true
      data = @compact_index.versions
      @native_versions = BundlerCompactIndex::VersionsIndex.parse(data) if data && !data.empty?
      @native_versions
    end

    def info_checksums
      @info_checksums ||= lines(@compact_index.versions).each_with_object({}) do |line, checksums|
        parse_version_checksum(line, checksums)
      end
    end

    def lines(data)
      return [] if data.nil? || data.empty?
      lines = data.split("\n")
      header = lines.index("---")
      header ? lines[header + 1..-1] : lines
    end

    def gem_parser
      @gem_parser ||= Gem::Resolver::APISet::GemParser.new
    end

    # This is mostly the same as `split(" ", 3)` but it avoids allocating extra objects.
    # This method gets called at least once for every gem when parsing versions.
    def parse_version_checksum(line, checksums)
      return unless (name_end = line.index(" ")) # Artifactory bug causes blank lines in artifactory index files
      checksum_start = line.index(" ", name_end + 1)
      return unless checksum_start
      checksum_start += 1

      checksum_end = line.size - checksum_start

      line.freeze # allows slicing into the string to not allocate a copy of the line
      name = line[0, name_end]
      checksum = line[checksum_start, checksum_end]
      checksums[name.freeze] = checksum # freeze name since it is used as a hash key
    end
  end
end
