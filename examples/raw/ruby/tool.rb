# frozen_string_literal: true

# A tool worker in Ruby, written from protocol/README.md sections 5, 7, 10.10, 12 and 13 alone.
#
# Tools, each working only inside the workspace handle of the call (section 7.3) and within its grants:
#
#   file.read   {path}                          -> {path, encoding, content, bytes, sha256}       effects fs.read
#   file.write  {path, content, base_sha256}    -> {path, sha256, bytes, changed}                 effects fs.read, fs.write
#   ruby.test   {path}                          -> {passed, exit_status, output, truncated, ...}  effects fs.read, exec
#                                                  + evidence "tests"
#
# All three are idempotent, truthfully: reading and testing change nothing, and `file.write` checks the file
# before it writes. A file that already holds the new content is left alone (`changed: false`), so executing the
# same call again after a restart is harmless; a file that holds neither the base nor the new content is
# `stale_revision`. `base_sha256` null means "the file must not exist yet".
#
# Paths are workspace-relative with `/` separators. Absolute paths, `..` components, NUL bytes and symbolic
# links that lead outside the workspace root are refused with `validation_failed` (section 12, rule 6).
# `ruby.test` runs `ruby <path>` in a child process with an empty environment apart from PATH and LANG, the
# workspace root as working directory and HOME, a time limit that ends shortly before the call's deadline (at
# most 60 s) and a 64 KiB output cap: the `process` isolation it declares (section 10.12 makes that the
# serving worker's job).

require "digest"
require "rbconfig"
require_relative "wire"

class WorkspaceTools
  MAX_READ = 1024 * 1024
  MAX_OUTPUT = 64 * 1024
  MAX_TEST_SECONDS = 60
  DIGEST = { "type" => "string", "pattern" => "^sha256:[0-9a-f]{64}$" }.freeze
  PATH_SCHEMA = { "type" => "string", "minLength" => 1, "maxLength" => 4096 }.freeze

  TOOLS = [
    {
      "name" => "file.read",
      "description" => "Read one file of the workspace. Text comes back as utf8, anything else as base64.",
      "input_schema" => {
        "type" => "object", "properties" => { "path" => PATH_SCHEMA }, "required" => ["path"], "additionalProperties" => false
      },
      "output_schema" => {
        "type" => "object",
        "properties" => {
          "path" => { "type" => "string" }, "encoding" => { "enum" => %w[utf8 base64] }, "content" => { "type" => "string" },
          "bytes" => { "type" => "integer", "minimum" => 0 }, "sha256" => DIGEST
        },
        "required" => %w[path encoding content bytes sha256], "additionalProperties" => false
      },
      "effects" => ["fs.read"],
      "idempotent" => true,
      "path_args" => ["/path"]
    },
    {
      "name" => "file.write",
      "description" => "Replace one file of the workspace with new text, if it still has the digest the change was based on.",
      "input_schema" => {
        "type" => "object",
        "properties" => {
          "path" => PATH_SCHEMA, "content" => { "type" => "string" },
          "base_sha256" => { "anyOf" => [DIGEST, { "type" => "null" }] }
        },
        "required" => %w[path content base_sha256], "additionalProperties" => false
      },
      "output_schema" => {
        "type" => "object",
        "properties" => {
          "path" => { "type" => "string" }, "sha256" => DIGEST, "bytes" => { "type" => "integer", "minimum" => 0 },
          "changed" => { "type" => "boolean" }
        },
        "required" => %w[path sha256 bytes changed], "additionalProperties" => false
      },
      "effects" => ["fs.read", "fs.write"],
      "idempotent" => true,
      "path_args" => ["/path"]
    },
    {
      "name" => "ruby.test",
      "description" => "Run one Ruby test script of the workspace; it passes when the script exits with 0.",
      "input_schema" => {
        "type" => "object", "properties" => { "path" => PATH_SCHEMA }, "required" => ["path"], "additionalProperties" => false
      },
      "output_schema" => {
        "type" => "object",
        "properties" => {
          "passed" => { "type" => "boolean" }, "exit_status" => { "type" => %w[integer null] },
          "summary" => { "type" => "string" }, "output" => { "type" => "string" }, "truncated" => { "type" => "boolean" },
          "timed_out" => { "type" => "boolean" }, "duration_ms" => { "type" => "integer", "minimum" => 0 }
        },
        "required" => %w[passed exit_status summary output truncated timed_out duration_ms], "additionalProperties" => false
      },
      "effects" => ["fs.read", "exec"],
      "idempotent" => true,
      "isolation" => "process",
      "path_args" => ["/path"]
    }
  ].freeze

  # Which grants each tool needs on the workspace handle (section 10.4: fs.read, fs.write and exec).
  NEEDS = { "file.read" => ["fs.read"], "file.write" => ["fs.read", "fs.write"], "ruby.test" => ["fs.read", "exec"] }.freeze

  def info
    { "name" => "reins-raw-ruby-tools", "version" => "0.1.0" }
  end

  def capabilities
    []
  end

  def provides
    { "tools" => TOOLS }
  end

  def serves?(capability)
    capability.start_with?("tool:") && NEEDS.key?(capability.delete_prefix("tool:"))
  end

  def invoke(request, context)
    name = request["capability"].delete_prefix("tool:")
    root = workspace_root(request, NEEDS.fetch(name))
    args = request["args"]
    case name
    when "file.read" then read(root, args)
    when "file.write" then write(root, args)
    when "ruby.test" then test(root, args, context)
    end
  end

  private

  def failure(code, message, data = nil)
    Reins::Failure.new(code, message, data)
  end

  def invalid(path, reason)
    failure("validation_failed", reason, { "stage" => "input", "path" => path, "reason" => reason })
  end

  # The workspace handle is the only resource a call may touch (section 7.3), within its grants. A call
  # without a usable handle, or whose handle lacks a grant, fails with tool_failed and data.missing
  # (section 7.6, obligation 3).
  def workspace_root(request, needs)
    handle = request.dig("handles", "workspace")
    raise no_workspace("this tool needs a workspace handle with a root on this machine") unless handle.is_a?(Hash) && handle["root"].is_a?(String)

    grants = handle["grants"].is_a?(Array) ? handle["grants"] : []
    missing = needs - grants
    raise failure("tool_failed", "the workspace handle does not grant #{missing.join(', ')}", { "missing" => missing }) unless missing.empty?

    root = handle["root"]
    raise no_workspace("the workspace root is not an absolute path") unless root.start_with?("/")

    File.realpath(root)
  rescue SystemCallError
    raise no_workspace("the workspace root cannot be opened")
  end

  def no_workspace(message)
    failure("tool_failed", message, { "missing" => ["workspace"] })
  end

  # Resolves a workspace-relative path; the result is a real path inside the root (section 7.6 rule 3).
  def resolve(root, path, must_exist:)
    raise invalid("/path", "path is not a string") unless path.is_a?(String) && !path.empty?
    raise invalid("/path", "absolute paths are refused") if path.start_with?("/")
    raise invalid("/path", "NUL bytes are refused") if path.include?("\0")

    parts = path.split("/").reject { |part| part.empty? || part == "." }
    raise invalid("/path", "'..' components are refused") if parts.include?("..")
    raise invalid("/path", "the path names the workspace root") if parts.empty?

    target = File.join(root, *parts)
    if File.exist?(target) || File.symlink?(target)
      real = File.realpath(target)
      raise invalid("/path", "the path leads outside the workspace") unless inside?(root, real)

      real
    else
      raise failure("not_found", "#{path} does not exist", { "path" => path }) if must_exist

      parent = File.realpath(File.dirname(target))
      raise invalid("/path", "the path leads outside the workspace") unless inside?(root, parent)

      File.join(parent, parts.last)
    end
  rescue Errno::ENOENT
    raise failure("not_found", "#{path} or a directory above it does not exist", { "path" => path })
  rescue Errno::ELOOP, Errno::EACCES, Errno::ENOTDIR => e
    raise invalid("/path", "the path cannot be resolved (#{e.class.name.split('::').last})")
  end

  def inside?(root, real)
    real.start_with?("#{root}/")
  end

  def digest(bytes)
    "sha256:#{Digest::SHA256.hexdigest(bytes)}"
  end

  def read(root, args)
    file = resolve(root, args["path"], must_exist: true)
    raise failure("validation_failed", "#{args['path']} is not a regular file", { "stage" => "input", "path" => "/path" }) unless File.file?(file)
    raise failure("x_file_too_large", "#{args['path']} is larger than #{MAX_READ} bytes") if File.size(file) > MAX_READ

    bytes = File.binread(file)
    text = bytes.dup.force_encoding(Encoding::UTF_8)
    utf8 = text.valid_encoding?
    {
      "value" => {
        "path" => args["path"], "encoding" => utf8 ? "utf8" : "base64",
        "content" => utf8 ? text : [bytes].pack("m0"), "bytes" => bytes.bytesize, "sha256" => digest(bytes)
      }
    }
  end

  def write(root, args)
    content = args["content"]
    raise invalid("/content", "content is not a string") unless content.is_a?(String)

    base = args["base_sha256"]
    raise invalid("/base_sha256", "base_sha256 is not a digest or null") unless base.nil? || (base.is_a?(String) && base.match?(/\Asha256:[0-9a-f]{64}\z/))

    file = resolve(root, args["path"], must_exist: false)
    bytes = content.b
    wanted = digest(bytes)
    current = File.file?(file) ? digest(File.binread(file)) : nil
    raise failure("validation_failed", "#{args['path']} is not a regular file", { "stage" => "input", "path" => "/path" }) if File.exist?(file) && !File.file?(file)

    result = { "path" => args["path"], "sha256" => wanted, "bytes" => bytes.bytesize }
    return { "value" => result.merge("changed" => false) } if current == wanted # done before: nothing to do

    unless current == base
      raise failure("stale_revision", "#{args['path']} changed since the edit was proposed", { "paths" => [args["path"]] })
    end

    temporary = File.join(File.dirname(file), ".#{File.basename(file)}.reins-#{Process.pid}-#{Thread.current.object_id}")
    mode = current ? File.stat(file).mode & 0o7777 : 0o644
    File.open(temporary, File::WRONLY | File::CREAT | File::EXCL | File::NOFOLLOW, mode) do |out|
      out.write(bytes)
      out.flush
      out.fsync
    end
    File.rename(temporary, file)
    { "value" => result.merge("changed" => true) }
  ensure
    File.unlink(temporary) if temporary && File.exist?(temporary)
  end

  def test(root, args, context)
    script = resolve(root, args["path"], must_exist: true)
    raise failure("validation_failed", "#{args['path']} is not a regular file", { "stage" => "input", "path" => "/path" }) unless File.file?(script)

    # Stop the test early enough to reply before the call's deadline (a reply after it is late, section 7.5):
    # a tenth of the time that is left, at least 0.25 s and at most 1 s, is kept for the reply.
    left = context.remaining || MAX_TEST_SECONDS
    limit = [left - (left / 10.0).clamp(0.25, 1.0), MAX_TEST_SECONDS].min
    started = Process.clock_gettime(Process::CLOCK_MONOTONIC)
    reader, writer = IO.pipe
    env = { "PATH" => ENV.fetch("PATH", "/usr/bin:/bin"), "LANG" => "C.UTF-8", "HOME" => root }
    # "./" keeps a file named like an option ("-e...") from being read as one.
    pid = Process.spawn(env, RbConfig.ruby, "--disable-gems", "./#{script.delete_prefix("#{root}/")}",
                        chdir: root, unsetenv_others: true, pgroup: true, in: File::NULL, out: writer, err: writer,
                        close_others: true)
    writer.close
    context.on_cancel { stop_group(pid) }
    output, truncated, timed_out = collect(reader, started + limit, context)
    stop_group(pid) if timed_out
    _, status = Process.wait2(pid)
    reader.close
    raise failure("cancelled", "the test was stopped") if context.cancelled?

    passed = !timed_out && status.exitstatus == 0
    text = output.dup.force_encoding(Encoding::UTF_8).scrub("�")
    last = text.lines.map(&:strip).reject(&:empty?).last.to_s
    summary = timed_out ? "#{args['path']}: timed out after #{format('%.1f', limit)} s" : "#{args['path']}: exit #{status.exitstatus.inspect}; #{last}"
    duration = ((Process.clock_gettime(Process::CLOCK_MONOTONIC) - started) * 1000).round
    value = {
      "passed" => passed, "exit_status" => status.exitstatus, "summary" => summary[0, 300], "output" => text,
      "truncated" => truncated, "timed_out" => timed_out, "duration_ms" => duration
    }
    evidence = {
      "name" => "tests", "passed" => passed, "summary" => summary[0, 300],
      "data" => { "script" => args["path"], "exit_status" => status.exitstatus, "duration_ms" => duration }
    }
    { "value" => value, "evidence" => [evidence] }
  end

  # Reads the child's output until it closes, the time is up or the call is cancelled. Each chunk goes to the
  # host as a stream item (tool.progress); at most MAX_OUTPUT bytes are kept.
  def collect(reader, until_time, context)
    output = +""
    truncated = false
    pending = +"".b # bytes of a character that the next chunk completes: a delta never splits a code point
    loop do
      left = until_time - Process.clock_gettime(Process::CLOCK_MONOTONIC)
      return [output, truncated, true] if left <= 0
      return [output, truncated, false] if context.cancelled?

      ready = IO.select([reader], nil, nil, [left, 0.2].min)
      next unless ready

      chunk = begin
        reader.read_nonblock(8192)
      rescue IO::WaitReadable
        next
      rescue EOFError
        return [output, truncated, false]
      end
      room = MAX_OUTPUT - output.bytesize
      truncated ||= chunk.bytesize > room
      output << chunk.byteslice(0, [room, 0].max)
      text, pending = utf8_prefix(pending + chunk.b)
      context.delta({ "stream" => "output", "text" => text }) unless truncated || text.empty?
    end
  end

  # Splits bytes into the longest prefix that ends on a character boundary (as UTF-8 text, invalid sequences
  # replaced by U+FFFD) and the 1 to 3 bytes of an unfinished character at the end.
  def utf8_prefix(bytes)
    size = bytes.bytesize
    cut = size
    (1..[3, size].min).each do |back|
      byte = bytes.getbyte(size - back)
      next if byte & 0xC0 == 0x80 # a continuation byte: look further back
      break if byte < 0xC0 || byte >= 0xF8 # ASCII or not a lead byte: nothing unfinished

      need = if byte >= 0xF0 then 4 elsif byte >= 0xE0 then 3 else 2 end
      cut = size - back if back < need
      break
    end
    [bytes.byteslice(0, cut).force_encoding(Encoding::UTF_8).scrub("�"), bytes.byteslice(cut..)]
  end

  def stop_group(pid)
    Process.kill(:KILL, -pid)
  rescue Errno::ESRCH, Errno::EPERM
    nil
  end
end

Reins::Wire.main(WorkspaceTools.new, ARGV) if $PROGRAM_NAME == __FILE__
