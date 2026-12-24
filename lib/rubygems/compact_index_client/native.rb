# frozen_string_literal: true

# Optional native acceleration for the compact index parser.
#
# The extension is not required: every call site keeps a pure Ruby fallback,
# and Rubygems installations without a compiler simply do not load it. Set
# RUBYGEMS_NO_COMPACT_INDEX_NATIVE=1 to force the Ruby implementation.

return if defined?(BundlerCompactIndex)
return if ENV["RUBYGEMS_NO_COMPACT_INDEX_NATIVE"]

if (native_path = ENV["RUBYGEMS_COMPACT_INDEX_NATIVE"])
  begin
    require native_path
  rescue LoadError
    # Fall through to the default lookup and then the Ruby parser.
  end
end

unless defined?(BundlerCompactIndex)
  begin
    require "bundler_compact_index"
  rescue LoadError
    dev_path = File.expand_path("../../../ext/bundler_compact_index/target/release/bundler_compact_index.bundle", __dir__)
    begin
      require dev_path if File.exist?(dev_path)
    rescue LoadError
      # The Ruby implementation remains available.
    end
  end
end
