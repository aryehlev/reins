# frozen_string_literal: true

# A scripted model worker in Ruby, written from protocol/README.md sections 7.2, 7.3, 7.4 and 7.7 alone.
#
# It provides the model `ruby-scripted` (bind a role to it with `"provider": "ruby-scripted"`). It speaks the
# canonical chat shapes: `args` is a ChatRequest, the value a ChatOutput, the stream items ChatDelta `{text}`.
# It is deterministic and offline: answer n of a conversation is turn n of a script file, where n is the number
# of assistant messages already in `args.messages`. So the reply depends on the request alone, a repeated call
# gets the same answer, and the worker keeps no state between requests (section 7.1).
#
#   ruby model.rb --script turns.json --stdio
#   turns.json: {"turns": [{"text": "..."}, {"text": "...", "delay_ms": 2500}]}
#
# `delay_ms` (optional, at most 60000) makes a turn take that long, spread over its stream items, as a slow
# model would; the delay ends early when the call is cancelled. test_raw.py uses it to make a remote worker
# hold a lease past half its lifetime, so that the worker has to renew it (section 11.6).
#
# Usage is reported as a byte count divided by four, rounded up: a stand-in for a tokenizer, stated here so
# that nobody mistakes it for one.

require_relative "wire"

class ScriptedModel
  NAME = "ruby-scripted"

  def initialize
    @script = nil
  end

  def option(arg, args)
    return false unless arg == "--script"

    @script = args.shift
    true
  end

  def info
    { "name" => "reins-raw-ruby-model", "version" => "0.1.0" }
  end

  def capabilities
    []
  end

  def provides
    { "models" => [{ "name" => NAME, "description" => "Answers from a script: turn n of the script is the n-th assistant turn." }] }
  end

  def serves?(capability)
    capability == "model:#{NAME}"
  end

  def invoke(request, context)
    messages = chat_messages(request["args"])
    turn = messages.count { |message| message["role"] == "assistant" }
    turns = load_turns
    entry = turns[turn]
    raise Reins::Failure.new("model_failed", "the script has no turn #{turn}", { "turns" => turns.size }) unless entry

    text = entry["text"]
    delay = entry.fetch("delay_ms", 0)
    unless text.is_a?(String) && delay.is_a?(Integer) && delay.between?(0, 60_000)
      raise Reins::Failure.new("model_failed", "turn #{turn} of the script needs a string text and a delay_ms of 0 to 60000")
    end

    pieces = chunks(text)
    pieces.each do |chunk|
      pause(delay / 1000.0 / pieces.size, context)
      break if context.cancelled?

      context.delta({ "text" => chunk })
    end
    raise Reins::Failure.new("cancelled", "the call was cancelled") if context.cancelled?

    input = request["args"]["system"].to_s.bytesize + messages.sum { |message| content_bytes(message["content"]) }
    usage = { "input_tokens" => (input + 3) / 4, "output_tokens" => (text.bytesize + 3) / 4 }
    { "value" => { "text" => text, "tool_calls" => [], "stop" => "end", "usage" => usage } }
  end

  private

  def chat_messages(args)
    messages = args["messages"]
    unless messages.is_a?(Array) && messages.all? { |message| message.is_a?(Hash) && %w[user assistant].include?(message["role"]) }
      raise Reins::Failure.new("validation_failed", "args is not a chat request with messages",
                               { "stage" => "input", "path" => "/messages" })
    end
    messages
  end

  def content_bytes(content)
    return content.bytesize if content.is_a?(String)
    return 0 unless content.is_a?(Array)

    content.sum { |block| block.is_a?(Hash) ? (block["text"] || block["content"]).to_s.bytesize : 0 }
  end

  def load_turns
    raise Reins::Failure.new("model_failed", "the worker was started without --script") unless @script

    turns = JSON.parse(File.read(@script, encoding: "UTF-8"))["turns"]
    raise Reins::Failure.new("model_failed", "the script has no list of turns") unless turns.is_a?(Array)

    turns
  rescue SystemCallError, JSON::ParserError => e
    raise Reins::Failure.new("model_failed", "the script cannot be read (#{e.class})")
  end

  def pause(seconds, context)
    finish = Process.clock_gettime(Process::CLOCK_MONOTONIC) + seconds
    until context.cancelled?
      left = finish - Process.clock_gettime(Process::CLOCK_MONOTONIC)
      break if left <= 0

      sleep([left, 0.05].min)
    end
  end

  # Up to four stream items, cut at line ends, so that the host sees model.delta events.
  def chunks(text)
    lines = text.lines
    size = [(lines.size / 4.0).ceil, 1].max
    lines.each_slice(size).map(&:join)
  end
end

Reins::Wire.main(ScriptedModel.new, ARGV) if $PROGRAM_NAME == __FILE__
