-- notify_parent is the way back from task_message: a background subagent tells
-- its parent something before its result is due.

local DESCRIPTION =
  [[Message the agent that started you while you keep working. Only works when you run in the background.
Use it for what changes the parent's next step now: a blocker, a question, a finding other work depends on. Not for progress, and not for your final result. An answer, if any, arrives as a message after your current step, so carry on without waiting.]]
local MESSAGE_DESCRIPTION = "What the parent should know, understandable without your context"
local SENT = "Message sent. Carry on."

maki.api.register_tool({
  name = "notify_parent",
  description = DESCRIPTION,
  audiences = { "research_sub", "general_sub" },
  schema = {
    type = "object",
    required = { "message" },
    additionalProperties = false,
    properties = {
      { name = "message", type = "string", description = MESSAGE_DESCRIPTION },
    },
  },
  header = function(input)
    return input.message
  end,
  handler = function(input, ctx)
    local sent, err = maki.task.notify_parent(ctx, input.message)
    if not sent then
      return { llm_output = err, is_error = true }
    end
    return SENT
  end,
})
