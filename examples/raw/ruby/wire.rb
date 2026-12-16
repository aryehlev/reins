# frozen_string_literal: true

# The wire side of a Reins worker, written from protocol/README.md alone (sections 2, 3, 4, 7, 11.6 and 13).
#
# A worker is a handler object plus a transport. The handler answers `hello` data, `decide` and `invoke`; the
# transport is either the JSON Lines pipe of section 2 (the runtime starts the worker) or the remote-worker
# lease loop of section 11.6 (the worker connects to the runtime's HTTP endpoint). The handler code is the same
# for both: `Reins::Wire.main(handler, ARGV)` picks the transport from the command line.
#
#   ruby controller.rb --stdio
#   ruby controller.rb --http http://127.0.0.1:8411 --worker ruby-controller --token-file /path/to/token
#
# The token of a remote worker comes from `--token-file` or the environment variable REINS_WORKER_TOKEN, never
# from the command line itself, so it does not show in process listings. A remote worker stops on SIGTERM or
# SIGINT: it asks for no new lease, answers the requests it holds, and exits with 0.
#
# Only the Ruby standard library is used: json, net/http, timeout and uri (with socket underneath) here; digest
# and rbconfig in tool.rb.

require "json"
require "net/http"
require "timeout"
require "uri"

module Reins
  PROTOCOL = 1
  BASE_CAPABILITIES = %w[model tool finish fail].freeze
  MAX_LINE = 16 * 1024 * 1024 # bytes, line feed included (section 2.1)
  MAX_INT = (2**53) - 1       # section 2.6
  ID_RE = /\A[!-~]{1,200}\z/  # section 2.4
  NAME_RE = /\A[A-Za-z0-9_][A-Za-z0-9_.-]{0,127}\z/

  # An error to report as `{"error": ...}` (section 4.1).
  class Failure < StandardError
    attr_reader :code, :data, :retryable

    def initialize(code, message, data = nil, retryable: nil)
      super(message)
      @code = code
      @data = data
      @retryable = retryable
    end

    def to_error
      error = { "code" => @code, "message" => message }
      error["retryable"] = @retryable unless @retryable.nil?
      error["data"] = @data if @data
      error
    end
  end

  # A Hash that refuses a member name it already holds: section 2.1 rule 7 (no duplicate member names).
  class StrictObject < Hash
    def []=(key, value)
      raise JSON::ParserError, "duplicate member #{key.inspect}" if key?(key)

      super
    end
  end

  module JSONText
    module_function

    # Parses one message (a line without its line feed, or an HTTP body) as section 2.1 describes.
    # Returns [object, nil] or [nil, reason]. A reason means the text is malformed (section 2.7, step 1).
    def parse_message(bytes)
      text = bytes.dup.force_encoding(Encoding::UTF_8)
      return [nil, "not valid UTF-8"] unless text.valid_encoding?
      return [nil, "starts with a byte order mark"] if text.start_with?("﻿")

      begin
        value = JSON.parse(text, object_class: StrictObject, allow_nan: false, create_additions: false)
      rescue JSON::ParserError => e
        # Ruby's json (2.7) also lands here for an unpaired surrogate escape such as "\ud83d". Section 2.6
        # lets a worker that cannot read such a line treat it as a fault of the connection.
        return [nil, "not a JSON text: #{e.message[0, 200]}"]
      end
      return [nil, "not a JSON object"] unless value.is_a?(Hash)

      [value, nil]
    end

    # Section 2.6: integers within +-(2^53 - 1), no infinities (Ruby reads 1e400 as Infinity), strings that are
    # sequences of Unicode scalar values. Returns the JSON Pointer of the first offending value, or nil.
    def first_bad_value(value, pointer = "")
      case value
      when Hash
        value.each do |key, member|
          return pointer unless key.valid_encoding?

          bad = first_bad_value(member, "#{pointer}/#{escape_pointer(key)}")
          return bad if bad
        end
        nil
      when Array
        value.each_with_index do |item, index|
          bad = first_bad_value(item, "#{pointer}/#{index}")
          return bad if bad
        end
        nil
      when Integer then value.abs > MAX_INT ? pointer : nil
      when Float then value.finite? ? nil : pointer
      when String then value.valid_encoding? ? nil : pointer
      end
    end

    def escape_pointer(token)
      token.gsub("~", "~0").gsub("/", "~1")
    end

    # One line of JSON: JSON.generate escapes line feeds and carriage returns inside strings and never writes
    # them between tokens (section 2.1 rule 2).
    def line(message)
      text = JSON.generate(message)
      raise Failure.new("internal", "reply larger than the line limit") if text.bytesize + 1 > MAX_LINE

      "#{text}\n"
    end
  end

  # What a handler gets with each request: the negotiated capabilities, a way to send stream items, and
  # cancellation (a `cancel` notification on a pipe; an answer of renew, delta or reply over HTTP).
  class Context
    attr_reader :negotiated, :deadline

    def initialize(negotiated:, deadline_ms: nil, delta: nil, log: nil)
      @negotiated = negotiated
      @deadline = deadline_ms ? monotonic + (deadline_ms / 1000.0) : nil
      @delta = delta
      @log = log
      @cancelled = nil
      @hooks = []
      @lock = Mutex.new
    end

    def monotonic
      Process.clock_gettime(Process::CLOCK_MONOTONIC)
    end

    # Seconds left of the request's deadline, or nil when it has none.
    def remaining
      @deadline && [@deadline - monotonic, 0.0].max
    end

    def capability?(name)
      @negotiated.include?(name)
    end

    def delta(value)
      @delta&.call(value) unless cancelled?
    end

    def cancelled?
      !@cancelled.nil?
    end

    attr_reader :cancelled

    # Registers a block that stops the work, for example by killing a child process. Runs at once when the
    # request was already cancelled.
    def on_cancel(&hook)
      run_now = false
      @lock.synchronize do
        if @cancelled then run_now = true else @hooks << hook end
      end
      hook.call if run_now
    end

    def cancel!(reason)
      hooks = @lock.synchronize do
        return if @cancelled

        @cancelled = reason
        @hooks.dup
      end
      hooks.each do |hook|
        hook.call
      rescue StandardError => e
        log("stopping work after #{reason} failed: #{e.message}")
      end
    end

    def log(text)
      @log&.call(text)
    end
  end

  # Turns one parsed request into its reply. Shared by both transports: everything above this is framing.
  module Dispatch
    module_function

    def negotiate(offered, mine)
      (BASE_CAPABILITIES + (offered & mine)).uniq
    end

    def hello_result(handler)
      {
        "protocol" => PROTOCOL,
        "worker" => handler.info,
        "capabilities" => BASE_CAPABILITIES | handler.capabilities,
        "provides" => handler.provides
      }
    end

    # Section 2.7 steps 3 to 7 and section 13, for a request that is not `hello` (the pipe loop handles
    # `hello`). Returns the reply message, or nil for a notification.
    def handle(handler, message, context)
      id = message["id"]
      payload = begin
        case kind_of(message)
        when :decide then decision(handler, message, context)
        when :invoke then invocation(handler, message, context)
        else raise Failure.new("unsupported_op", "this worker does not serve op #{message['op'].inspect}",
                               { "op" => message["op"].to_s[0, 128] })
        end
      rescue Failure => e
        { "error" => e.to_error }
      rescue StandardError => e
        context.log("#{e.class}: #{e.message}")
        { "error" => { "code" => "internal", "message" => "the worker failed: #{e.class}" } }
      end
      { "v" => PROTOCOL, "id" => id }.merge(payload)
    end

    # The JSON text of a reply, without its line feed. A reply that cannot be sent as it is (larger than a message
    # may be, section 2.1, or holding a string that is not UTF-8) becomes an `internal` error reply, so that the
    # request is still answered instead of left to its deadline.
    def reply_text(reply)
      text = begin
        JSON.generate(reply)
      rescue JSON::GeneratorError, EncodingError => e
        return JSON.generate(internal_error(reply, "the reply cannot be encoded as JSON (#{e.class})"))
      end
      return text if text.bytesize < MAX_LINE

      JSON.generate(internal_error(reply, "the reply needs #{text.bytesize} bytes, more than the #{MAX_LINE - 1} a " \
                                          "message may hold; larger content travels as an artifact"))
    end

    def internal_error(reply, text)
      { "v" => PROTOCOL, "id" => reply["id"], "error" => { "code" => "internal", "message" => text } }
    end

    def kind_of(message)
      op = message["op"]
      return :decide if op == "decide" || (!message.key?("op") && message.key?("event"))
      return :invoke if op == "invoke"

      :other
    end

    def decision(handler, request, context)
      check_request(request, %w[v op id run controller input state event signals budget],
                    %w[v id run input state event])
      raise invalid("/state", "state is not an object") unless request["state"].is_a?(Hash)
      event = request["event"]
      raise invalid("/event", "event is not an object with a string type") unless event.is_a?(Hash) && event["type"].is_a?(String)
      raise invalid("/run", "run is not an identifier") unless request["run"].is_a?(String) && request["run"].match?(ID_RE)

      unless handler.respond_to?(:decide)
        raise Failure.new("not_found", "this worker provides no controller", request.slice("controller"))
      end

      reply = handler.decide(request, context)
      out = { "state" => reply.fetch("state"), "action" => reply.fetch("action") }
      emit = reply["emit"]
      out["emit"] = emit if emit && !emit.empty? && context.capability?("emit")
      out
    end

    def invocation(handler, request, context)
      check_request(request, %w[v op id capability run args deadline_ms effect handles options],
                    %w[v op id capability run args deadline_ms])
      raise invalid("/args", "args is not an object") unless request["args"].is_a?(Hash)
      deadline = request["deadline_ms"]
      raise invalid("/deadline_ms", "deadline_ms is not a positive integer") unless deadline.is_a?(Integer) && deadline >= 1

      capability = request["capability"]
      unless handler.respond_to?(:invoke) && capability.is_a?(String) && handler.serves?(capability)
        raise Failure.new("unsupported_capability", "this worker does not provide #{capability.to_s[0, 140]}",
                          { "capability" => capability.to_s[0, 140] })
      end

      reply = handler.invoke(request, context)
      out = { "value" => reply.fetch("value") }
      out["evidence"] = reply["evidence"] if reply["evidence"]
      out
    end

    # A light version of step 7: required members present, nothing outside the definition except x_ members.
    def check_request(request, allowed, required)
      required.each { |name| raise invalid("/#{name}", "member #{name} is required") unless request.key?(name) }
      request.each_key do |name|
        next if allowed.include?(name) || name.start_with?("x_")

        raise invalid("/#{JSONText.escape_pointer(name)}", "unknown member #{name}")
      end
    end

    def invalid(path, reason)
      Failure.new("invalid_message", reason, { "path" => path, "reason" => reason })
    end
  end

  # The JSON Lines transport of sections 2.1 and 2.3, in the shape of the loop of section 13.
  class PipeServer
    MAX_PARALLEL = 32

    def initialize(handler, input: $stdin, output: $stdout, errors: $stderr)
      @handler = handler
      @input = input
      @output = output
      @errors = errors
      @write_lock = Mutex.new
      @negotiated = BASE_CAPABILITIES.dup
      @inflight = {} # id => [thread, context]
      @lock = Mutex.new
      [@input, @output].each(&:binmode)
      @output.sync = true
    end

    def log(text)
      @errors.write("#{@handler.info['name']}: #{text}\n")
    rescue IOError, SystemCallError
      nil
    end

    def write(message)
      emit(JSONText.line(message))
    end

    def emit(line)
      @write_lock.synchronize do
        @output.write(line)
        @output.flush
      end
    rescue Errno::EPIPE, IOError
      log("standard output is closed; stopping")
      exit!(0)
    end

    def run
      while (line = read_line)
        next if line == :too_long

        receive(line)
      end
      shutdown
    end

    # Reads one line, split on LF (0x0A) only (section 2.1 rule 3). Returns :too_long for a line over the
    # limit, after discarding it, and nil at end of input.
    def read_line
      line = @input.gets("\n", MAX_LINE + 1)
      return nil if line.nil?

      if line.bytesize > MAX_LINE || (line.bytesize == MAX_LINE && !line.end_with?("\n"))
        log("discarded a line longer than #{MAX_LINE} bytes")
        until line.nil? || line.end_with?("\n")
          line = @input.gets("\n", 1 << 20)
        end
        return :too_long
      end
      line.chomp("\n").chomp("\r")
    end

    def receive(line)
      return if line.strip.empty? # rule 4: ignore an empty line

      message, reason = JSONText.parse_message(line)
      if reason
        log("malformed line (#{reason}); discarded")
        return
      end
      id = message["id"]
      if %w[event end].include?(message["op"]) && !message.key?("id")
        log("ignored a #{message['op']} notification, which only hosts receive")
        return
      end
      unless id.is_a?(String) && id.valid_encoding?
        log("a message without a readable string id; discarded")
        return
      end
      op = message["op"]
      # Notifications are never answered (section 2.2); a worker only ever receives `cancel`.
      return cancel(id) if op == "cancel"

      if message["v"] != PROTOCOL # step 3
        return reply_error(id, "unsupported_version", "protocol version #{message['v'].inspect} is not supported",
                           { "received" => message["v"], "supported" => { "min" => PROTOCOL, "max" => PROTOCOL } })
      end
      if op.nil? && !message.key?("event") # section 13: a worker receives no replies
        return reply_error(id, "invalid_message", "a worker receives no replies in version 1", { "path" => "/op" })
      end
      unless op.nil? || %w[hello decide invoke].include?(op) # step 4
        return reply_error(id, "unsupported_op", "this worker does not know op #{op.to_s[0, 64].inspect}",
                           { "op" => op.to_s[0, 128] })
      end
      bad = JSONText.first_bad_value(message) # part of step 7
      return reply_error(id, "invalid_message", "a value is outside what section 2.6 allows", { "path" => bad }) if bad

      op == "hello" ? hello(message) : start_request(message)
    end

    def reply_error(id, code, text, data)
      write({ "v" => PROTOCOL, "id" => id, "error" => { "code" => code, "message" => text, "data" => data } })
    end

    def hello(message)
      range = message["protocol"]
      offered = message["capabilities"]
      unless range.is_a?(Hash) && range["min"].is_a?(Integer) && range["max"].is_a?(Integer) && offered.is_a?(Array)
        write({ "v" => PROTOCOL, "id" => message["id"],
                "error" => { "code" => "invalid_message", "message" => "hello needs protocol {min, max} and capabilities",
                             "data" => { "path" => "/protocol" } } })
        return
      end
      unless range["min"] <= PROTOCOL && PROTOCOL <= range["max"]
        write({ "v" => PROTOCOL, "id" => message["id"],
                "error" => { "code" => "unsupported_version", "message" => "this worker speaks protocol 1 only",
                             "data" => { "received" => range["min"], "supported" => { "min" => PROTOCOL, "max" => PROTOCOL } } } })
        return
      end
      @negotiated = Dispatch.negotiate(offered.grep(String), @handler.capabilities)
      write({ "v" => PROTOCOL, "id" => message["id"], "result" => Dispatch.hello_result(@handler) })
    end

    # decide and invoke run on threads of their own, so that a `cancel` can reach work that is in flight.
    def start_request(message)
      id = message["id"]
      deadline = message["deadline_ms"].is_a?(Integer) ? message["deadline_ms"] : nil
      context = Context.new(negotiated: @negotiated, deadline_ms: deadline, log: method(:log),
                            delta: ->(value) { write({ "v" => PROTOCOL, "id" => id, "delta" => value }) })
      wait_for_room
      entry = [nil, context]
      @lock.synchronize { @inflight[id] = entry }
      entry[0] = Thread.new do
        reply = Dispatch.handle(@handler, message, context)
        # After a `cancel` the runtime discards whatever arrives (section 7.5), so nothing is written.
        emit("#{Dispatch.reply_text(reply)}\n") unless context.cancelled?
      ensure
        @lock.synchronize { @inflight.delete(id) if @inflight[id].equal?(entry) }
      end
    end

    def wait_for_room
      loop do
        busy = @lock.synchronize { @inflight.size }
        return if busy < MAX_PARALLEL

        sleep 0.01
      end
    end

    # Section 7.5: stop the work for that id, write nothing; an unknown id is ignored.
    def cancel(id)
      entry = @lock.synchronize { @inflight[id] }
      entry&.last&.cancel!("cancelled")
    end

    # Section 2.3: at end of input stop accepting work and exit promptly.
    def shutdown
      entries = @lock.synchronize { @inflight.values }
      entries.each { |_, context| context.cancel!("cancelled") }
      deadline = Process.clock_gettime(Process::CLOCK_MONOTONIC) + 2
      entries.each do |thread, _|
        left = deadline - Process.clock_gettime(Process::CLOCK_MONOTONIC)
        thread&.join([left, 0].max)
      end
    end
  end

  # The remote-worker loop of sections 11.6 and 13: announce, lease, handle, renew, reply.
  class RemoteServer
    LEASE_WAIT_MS = 30_000
    # The shortest time between two renewals, in seconds: a runtime that answers with a tiny expires_in_ms does
    # not make the worker renew in a tight loop.
    MIN_RENEW_WAIT = 0.1

    def initialize(handler, url:, worker:, token:, parallel: 1, errors: $stderr)
      @handler = handler
      @base = URI(url.chomp("/"))
      raise ArgumentError, "the URL must be http or https" unless %w[http https].include?(@base.scheme)

      @worker = worker
      @token = token
      @parallel = parallel
      @errors = errors
      @negotiated = BASE_CAPABILITIES.dup
      @announce_lock = Mutex.new
      @stopping = false
      @busy = 0
      @busy_lock = Mutex.new
    end

    # Every line goes through here, and a server may put the token into what it answers (an error message that
    # quotes the Authorization header): it is replaced before anything is written.
    def log(text)
      text = text.to_s.gsub(@token, "[token]")
      @errors.write("#{@handler.info['name']}: #{text}\n")
      @errors.flush
    rescue IOError, SystemCallError
      nil
    end

    # Serves until SIGTERM or SIGINT. Then no new lease is asked for, requests in hand are answered (each is
    # bounded by its own deadline; at most STOP_GRACE seconds are waited), and a lease poll still waiting is
    # abandoned: a lease the runtime grants to it after all is never renewed and expires (section 11.6), so the
    # request goes back to its queue.
    STOP_GRACE = 30

    def run
      wake_r, wake_w = IO.pipe
      %w[INT TERM].each do |signal|
        trap(signal) do
          @stopping = true
          wake_w.write_nonblock("x", exception: false)
        end
      end
      announce
      unless @stopping
        threads = Array.new(@parallel) { |slot| Thread.new { lease_loop(slot) } }
        Thread.new do
          threads.each(&:join)
          wake_w.write_nonblock("x", exception: false)
        end
        wake_r.wait_readable
      end
      give_up = monotonic + STOP_GRACE
      sleep(0.05) while busy? && monotonic < give_up
      log("stopped")
    end

    def busy?
      @busy_lock.synchronize { @busy.positive? }
    end

    def busy(delta)
      @busy_lock.synchronize { @busy += delta }
    end

    # Percent-encodes every byte outside A-Z a-z 0-9 - . _ ~, with upper-case hex digits (section 11.3).
    def self.segment(value)
      value.b.gsub(/[^A-Za-z0-9\-._~]/n) { |byte| format("%%%02X", byte.ord) }
    end

    def worker_path(suffix)
      "#{@base.path}/v1/workers/#{RemoteServer.segment(@worker)}#{suffix}"
    end

    def announce
      body = {
        "protocol" => { "min" => PROTOCOL, "max" => PROTOCOL },
        "worker" => @handler.info,
        "capabilities" => BASE_CAPABILITIES | @handler.capabilities,
        "provides" => @handler.provides
      }
      @announce_lock.synchronize do
        attempt = 0
        loop do
          status, answer, headers = post(worker_path("/hello"), body, timeout: 30)
          if status == 200 && answer.is_a?(Hash) && answer["capabilities"].is_a?(Array)
            @negotiated = Dispatch.negotiate(answer["capabilities"].grep(String), @handler.capabilities)
            log("announced as #{@worker}; negotiated #{@negotiated.join(',')}")
            return
          end
          fatal!("announce", status, answer) if status && ![0, 204, 500].include?(status) && status < 600
          return if @stopping

          attempt += 1
          sleep(retry_after(headers) || backoff(attempt))
        end
      end
    end

    def lease_loop(slot)
      attempt = 0
      until @stopping
        status, answer, headers = post(worker_path("/lease"), { "wait_ms" => LEASE_WAIT_MS },
                                       timeout: (LEASE_WAIT_MS / 1000) + 30)
        case status
        when 200
          attempt = 0
          next unless lease?(answer)

          busy(1)
          begin
            handle_lease(answer)
          ensure
            busy(-1)
          end
        when 204
          attempt = 0
          after = retry_after(headers)
          sleep(after) if after
        when 409
          error = answer.is_a?(Hash) ? answer["error"] : nil
          if error.is_a?(Hash) && error["code"] == "conflict" && error.dig("data", "reason") == "hello_required"
            announce
          else
            fatal!("lease", status, answer)
          end
        when 400, 401, 404
          fatal!("lease", status, answer)
        when 500 # with Retry-After the next lease waits that long (section 11.7); without, it backs off
          attempt += 1
          after = retry_after(headers)
          log("lease slot #{slot}: #{status} #{answer.dig('error', 'code') if answer.is_a?(Hash)}; retrying")
          sleep(after || backoff(attempt))
        else # a transport failure (status nil) or an answer that is not a protocol answer
          attempt += 1
          log("lease slot #{slot}: no protocol answer (#{status.inspect}); retrying")
          sleep(backoff(attempt))
        end
      end
    end

    def lease?(answer)
      answer.is_a?(Hash) && answer["lease"].is_a?(String) && answer["expires_in_ms"].is_a?(Integer) &&
        answer["request"].is_a?(Hash) && answer["request"]["id"].is_a?(String)
    end

    def handle_lease(lease)
      request = lease["request"]
      lease_id = lease["lease"]
      lease_path = worker_path("/leases/#{RemoteServer.segment(lease_id)}")
      id = request["id"]
      deadline = request["deadline_ms"].is_a?(Integer) ? request["deadline_ms"] : nil
      context = nil
      context = Context.new(
        negotiated: @negotiated, deadline_ms: deadline, log: method(:log),
        delta: lambda do |value|
          status, answer, = post("#{lease_path}/delta", { "v" => PROTOCOL, "id" => id, "delta" => value }, timeout: 30)
          stop_on(context, status, answer) unless status == 200
        end
      )
      # The handler runs on a thread of its own, so that a lease that ends (cancelled, deadline, expired) frees
      # this slot even when the handler never returns: it is told through the context and left behind.
      outcome = Queue.new
      context.on_cancel { outcome << :cancelled }
      renewer = Thread.new { renew_loop(lease_path, context, lease["expires_in_ms"]) }
      handler = Thread.new do
        outcome << Dispatch.handle(@handler, request, context)
      rescue Exception => e # rubocop:disable Lint/RescueException -- the slot must learn that the handler ended
        outcome << Dispatch.internal_error(request, "the worker failed: #{e.class}")
        raise
      end
      reply = outcome.pop
      renewer.kill
      renewer.join
      if reply == :cancelled || context.cancelled?
        left = handler.alive? ? "; its handler has not returned and is left behind" : ""
        log("request #{id}: not replying (#{context.cancelled})#{left}")
        return
      end
      send_reply(lease_path, reply)
    end

    # Renew when half of the lease is left (section 11.6), but at most every MIN_RENEW_WAIT seconds; the answer is
    # also how cancellation arrives. A renewal takes at most half the lease (at least a second).
    def renew_loop(lease_path, context, lease_ms)
      expires_at = monotonic + (lease_ms / 1000.0)
      next_at = monotonic + [lease_ms / 2000.0, MIN_RENEW_WAIT].max
      loop do
        sleep([next_at - monotonic, 0.01].max)
        break if context.cancelled?

        status, answer, = post("#{lease_path}/renew", nil, timeout: [lease_ms / 2000.0, 1].max)
        now = monotonic
        if status == 200 && answer.is_a?(Hash) && answer["expires_in_ms"].is_a?(Integer)
          lease_ms = answer["expires_in_ms"]
          expires_at = now + (lease_ms / 1000.0)
          next_at = now + [lease_ms / 2000.0, MIN_RENEW_WAIT].max
        elsif [409, 410, 504].include?(status)
          stop_on(context, status, answer)
          break
        elsif now >= expires_at
          context.cancel!("lease_expired")
          break
        else # no protocol answer: try again before the lease runs out
          next_at = now + [(expires_at - now) / 4, 1].min
        end
      end
    end

    def stop_on(context, status, answer)
      code = answer.is_a?(Hash) && answer["error"].is_a?(Hash) ? answer["error"]["code"] : "no protocol answer #{status.inspect}"
      context&.cancel!(code)
    end

    # Section 13: 200 or 410 lease_expired/answered is done; anything that is not a protocol answer is sent
    # again; any other protocol answer is final and reported on standard error.
    def send_reply(lease_path, reply)
      attempt = 0
      give_up = monotonic + 60
      text = Dispatch.reply_text(reply)
      loop do
        status, answer, = post("#{lease_path}/reply", text, timeout: 30)
        return if status == 200

        error = answer.is_a?(Hash) ? answer["error"] : nil
        if status && error.is_a?(Hash)
          unless status == 410 && error.dig("data", "reason") == "answered"
            log("reply to #{reply['id']} refused: #{status} #{error['code']} #{error['message']}")
          end
          return
        end
        attempt += 1
        if monotonic > give_up
          log("reply to #{reply['id']}: giving up after #{attempt} transport failures")
          return
        end
        sleep(backoff(attempt))
      end
    end

    def fatal!(step, status, answer)
      error = answer.is_a?(Hash) ? answer["error"] : nil
      detail = error.is_a?(Hash) ? "#{error['code']}: #{error['message']}" : "status #{status.inspect}"
      log("#{step} refused (#{detail}); stopping")
      exit!(3)
    end

    # Section 11.7: Retry-After is a number of seconds, at least 1. Returns nil when there is none, or when the
    # value is not such a number (a date, a sign, more than 2^31 - 1).
    def retry_after(headers)
      text = headers["retry-after"].to_s.strip
      return nil unless text.match?(/\A[0-9]{1,10}\z/) && text.to_i <= MAX_DELAY

      [text.to_i, 1].max
    end

    MAX_DELAY = (2**31) - 1

    def backoff(attempt)
      [0.2 * (2**[attempt, 5].min), 5].min
    end

    def monotonic
      Process.clock_gettime(Process::CLOCK_MONOTONIC)
    end

    # An answer longer than a message may be (section 11.7), or an exchange that outlasts its time.
    class TransportFailure < StandardError; end

    # One HTTP exchange, `timeout` seconds at most in all: connecting, sending, and reading an answer of at most
    # MAX_LINE bytes, so that a server that trickles an endless header section or body, or sends a huge one, is
    # cut off. Redirects are not followed (the token goes with every request). Returns [status, parsed body or
    # nil, headers]; status nil for a transport failure, and 0 for an answer that is not a protocol answer
    # (section 11.3: wrong media type, unexpected status). `body` is an object, or JSON text already.
    def post(path, body, timeout:)
      http = Net::HTTP.new(@base.host, @base.port, nil) # nil: never through a proxy from the environment
      http.use_ssl = @base.scheme == "https"
      http.open_timeout = [timeout, 10].min
      http.read_timeout = timeout
      http.write_timeout = 30
      request = Net::HTTP::Post.new(path)
      request["Authorization"] = "Bearer #{@token}"
      request["Accept"] = "application/json"
      # Otherwise Net::HTTP asks for gzip and inflates the answer itself: without a bound, and with Zlib errors
      # that are no transport failure.
      request["Accept-Encoding"] = "identity"
      if body
        request["Content-Type"] = "application/json"
        request.body = body.is_a?(String) ? body : JSON.generate(body)
      end
      status, headers, data = Timeout.timeout(timeout, TransportFailure, "no answer within #{timeout} s") do
        exchange(http, request)
      end
      return [status, nil, headers] if status == 204
      return [0, nil, headers] unless headers["content-type"].to_s.match?(%r{\Aapplication/json\s*(;|\z)}i)

      parsed, reason = JSONText.parse_message(data)
      return [0, nil, headers] if reason

      [status, parsed, headers]
    rescue StandardError => e # every way an exchange can fail is a transport failure (section 11.3)
      log("#{path}: transport failure (#{e.class}#{": #{e.message}" if e.is_a?(TransportFailure)})")
      [nil, nil, {}]
    end

    def exchange(http, request)
      http.start do |connection|
        connection.request(request) do |response|
          length = response.content_length
          raise TransportFailure, "the answer is longer than #{MAX_LINE} bytes" if length && length > MAX_LINE

          data = +""
          response.read_body do |chunk|
            data << chunk
            raise TransportFailure, "the answer is longer than #{MAX_LINE} bytes" if data.bytesize > MAX_LINE
          end
          return [response.code.to_i, response.each_header.to_h, data]
        end
      end
    end
  end

  module Wire
    module_function

    USAGE = <<~TEXT
      usage: ruby WORKER.rb [WORKER OPTIONS] --stdio
             ruby WORKER.rb [WORKER OPTIONS] --http URL --worker NAME [--token-file FILE] [--parallel N]
      --stdio        serve the JSON Lines pipe on standard input and output (the runtime starts the worker)
      --http URL     connect to the runtime's HTTP endpoint as the remote worker NAME and lease requests
      --token-file   file holding the bearer token; otherwise the variable REINS_WORKER_TOKEN
    TEXT

    # Parses the transport options and runs the worker. `extra` receives options it does not know.
    def main(handler, argv)
      mode = nil
      url = nil
      worker = nil
      token_file = nil
      parallel = 1
      args = argv.dup
      until args.empty?
        arg = args.shift
        case arg
        when "--stdio" then mode = :stdio
        when "--http" then mode = :http
                           url = args.shift
        when "--worker" then worker = args.shift
        when "--token-file" then token_file = args.shift
        when "--parallel" then parallel = Integer(args.shift || "x", exception: false) || 0
        when "--help"
          $stdout.write(USAGE)
          exit(0)
        else
          usage!("unknown argument #{arg.inspect}") unless handler.respond_to?(:option) && handler.option(arg, args)
        end
      end
      case mode
      when :stdio
        PipeServer.new(handler).run
      when :http
        usage!("--http needs --worker NAME") unless worker&.match?(NAME_RE)
        usage!("--parallel needs a number from 1 to 64") unless (1..64).cover?(parallel)
        token = read_token(token_file)
        RemoteServer.new(handler, url: url.to_s, worker: worker, token: token, parallel: parallel).run
      else
        usage!("choose a transport: --stdio or --http URL")
      end
    end

    # Section 11.2: a token has the syntax b64token of RFC 6750 and 32 to 1024 characters; a client MUST NOT send
    # one outside these bounds. The token is never printed.
    def read_token(file)
      raw = if file
              File.binread(file)
            else
              ENV.delete("REINS_WORKER_TOKEN").to_s
            end
      token = raw.strip
      unless token.match?(%r{\A[A-Za-z0-9\-._~+/]+=*\z}) && token.length.between?(32, 1024)
        usage!("the bearer token (from #{file ? 'the token file' : 'REINS_WORKER_TOKEN'}) is not a b64token of 32 to 1024 characters")
      end
      token
    rescue SystemCallError => e
      usage!("cannot read the token file: #{e.class}")
    end

    def usage!(text)
      $stderr.write("#{text}\n#{USAGE}")
      exit(2)
    end
  end
end
