# frozen_string_literal: true

# A controller worker in Ruby, written from protocol/README.md sections 6 and 13 alone.
#
# decide(input, state, event) -> (next_state, action) for a small repair task:
#
#   start                      -> tool  file.read  {path: input.file}
#   tool file.read  value V    -> model coder      chat request: the task and the file           (attempt 1)
#   model coder     value M    -> tool  file.write {path, content: the fenced block of M, base_sha256}
#   tool file.write value W    -> tool  ruby.test  {path: input.test}
#   tool ruby.test  passed     -> finish {file, sha256, attempts, test}
#   tool ruby.test  failed     -> model coder again with the failure, while attempts are left; else fail blocked
#   any event with an error    -> fail blocked, the error in data.cause
#   finish rejected (verify)   -> fail blocked, the gate's error in data.cause
#
# Everything the controller needs is in `state` (section 6.6): the phase, the attempt, the conversation and the
# digest the next write is based on. The same request always gets the same reply.
#
#   input: {"file": "greet.rb", "test": "test_greet.rb", "task": "...", "max_attempts": 2}

require_relative "wire"

class RepairController
  NAME = "ruby.repair"
  ROLE = "coder"
  READ = "file.read"
  WRITE = "file.write"
  TEST = "ruby.test"
  SYSTEM = "You repair one Ruby file. Answer with the complete corrected file in a single ```ruby fenced block."

  def info
    { "name" => "reins-raw-ruby-controller", "version" => "0.1.0" }
  end

  # Optional protocol capabilities this worker understands (section 3.3). The base set is always there.
  def capabilities
    %w[verify emit]
  end

  def provides
    { "controllers" => [{ "name" => NAME, "description" => "Read a file, ask a model for a fix, write it, run a test." }] }
  end

  def decide(request, context)
    wanted = request["controller"]
    if wanted && wanted != NAME
      raise Reins::Failure.new("not_found", "this worker provides the controller #{NAME} only", { "controller" => wanted })
    end

    input = request["input"]
    problem = input_problem(input)
    return fail_with(request["state"], "x_invalid_input", problem, nil) if problem

    state = request["state"]
    event = request["event"]
    return start(input) if event["type"] == "start"
    if event.key?("error")
      return fail_with(state, "blocked", "#{event['type']} action #{event['name'] || ''} failed".squeeze(" ").strip,
                       { "cause" => event["error"] })
    end

    case [event["type"], event["name"], state["phase"]]
    when ["tool", READ, "read"] then after_read(input, state, event["value"])
    when ["model", ROLE, "model"] then after_model(input, state, event["value"])
    when ["tool", WRITE, "write"] then after_write(input, state, event["value"])
    when ["tool", TEST, "test"] then after_test(input, state, event["value"], context)
    else
      fail_with(state, "blocked", "unexpected #{event['type']} event in phase #{state['phase'].inspect}",
                { "event" => event["type"], "name" => event["name"] })
    end
  end

  private

  def input_problem(input)
    return "input is not an object" unless input.is_a?(Hash)

    %w[file test task].each do |key|
      return "input.#{key} is not a non-empty string" unless input[key].is_a?(String) && !input[key].empty?
    end
    attempts = input.fetch("max_attempts", 2)
    return "input.max_attempts is not an integer from 1 to 10" unless attempts.is_a?(Integer) && attempts.between?(1, 10)

    nil
  end

  def start(input)
    reply({ "phase" => "read", "attempt" => 0 }, tool(READ, { "path" => input["file"] }))
  end

  def after_read(input, state, value)
    unless value.is_a?(Hash) && value["encoding"] == "utf8" && value["content"].is_a?(String)
      return fail_with(state, "blocked", "#{input['file']} is not a text file the model can read", nil)
    end

    prompt = "Task: #{input['task']}\n\nThe file #{input['file']} is:\n```ruby\n#{value['content']}```\n"
    messages = [{ "role" => "user", "content" => prompt }]
    next_state = { "phase" => "model", "attempt" => 1, "base" => value["sha256"], "messages" => messages }
    reply(next_state, model(messages))
  end

  def after_model(input, state, value)
    text = value.is_a?(Hash) ? value["text"] : nil
    content = fenced_block(text)
    messages = state["messages"] + [{ "role" => "assistant", "content" => text.to_s }]
    unless content
      return fail_with(state, "blocked", "the model did not answer with a fenced block", { "attempt" => state["attempt"] })
    end

    next_state = state.merge("phase" => "write", "messages" => messages)
    reply(next_state, tool(WRITE, { "path" => input["file"], "content" => content, "base_sha256" => state["base"] }))
  end

  def after_write(input, state, value)
    unless value.is_a?(Hash) && value["sha256"].is_a?(String)
      return fail_with(state, "blocked", "#{WRITE} returned an unexpected value", nil)
    end

    reply(state.merge("phase" => "test", "written" => value["sha256"]), tool(TEST, { "path" => input["test"] }))
  end

  def after_test(input, state, value, context)
    passed = value.is_a?(Hash) && value["passed"] == true
    emit = [{ "name" => "fix.checked", "data" => { "attempt" => state["attempt"], "passed" => passed } }]
    summary = value.is_a?(Hash) ? value["summary"].to_s : ""
    output_text = value.is_a?(Hash) ? value["output"].to_s : ""
    if passed
      output = { "file" => input["file"], "sha256" => state["written"], "attempts" => state["attempt"], "test" => summary }
      return reply(state.merge("phase" => "finish"), { "type" => "finish", "output" => output }, emit)
    end

    max = input.fetch("max_attempts", 2)
    if state["attempt"] >= max
      return fail_with(state, "blocked", "#{input['test']} still fails after #{state['attempt']} attempts",
                       { "failure" => tail(output_text) }, emit)
    end

    feedback = "The test #{input['test']} failed:\n```\n#{tail(output_text)}```\n" \
               "Answer with the complete corrected file again."
    messages = state["messages"] + [{ "role" => "user", "content" => feedback }]
    next_state = state.merge("phase" => "model", "attempt" => state["attempt"] + 1, "base" => state["written"],
                             "messages" => messages)
    next_state.delete("written")
    reply(next_state, model(messages), emit)
  end

  def tool(name, args)
    { "type" => "tool", "name" => name, "args" => args }
  end

  def model(messages)
    { "type" => "model", "name" => ROLE,
      "args" => { "system" => SYSTEM, "messages" => messages, "max_tokens" => 4096 } }
  end

  def reply(state, action, emit = nil)
    out = { "state" => state, "action" => action }
    out["emit"] = emit if emit # dropped by the transport unless `emit` was negotiated
    out
  end

  def fail_with(state, code, message, data, emit = nil)
    error = { "code" => code, "message" => message }
    error["data"] = data if data
    reply(state.is_a?(Hash) ? state : {}, { "type" => "fail", "error" => error }, emit)
  end

  # The first ```ruby (or bare ```) fenced block of a model answer, ending with a line feed.
  def fenced_block(text)
    return nil unless text.is_a?(String)

    match = text.match(/^```(?:ruby)?[ \t]*\n(.*?)^```[ \t]*$/m)
    match && match[1]
  end

  def tail(text, limit = 2000)
    text = text.byteslice(-limit, limit).scrub("") if text.bytesize > limit
    text.end_with?("\n") ? text : "#{text}\n"
  end
end

Reins::Wire.main(RepairController.new, ARGV) if $PROGRAM_NAME == __FILE__
