-- Prompts a session to go on after a turn failed on an error that a wait can
-- fix. Maki has already retried the request by then, so the waits are long and
-- the attempts few: nobody may be watching what they cost.

local MAX_DELAY_SECS = 900
local PROMPT = "The last request failed (%s). Continue from where you stopped."
local WAITING = "Turn failed, continuing in %ds (%d/%d)"
local GAVE_UP = "Turn failed again after %d automatic attempts"
local NOT_SENT = "Could not continue: %s"

local opts = maki.api.register_options({
  max_attempts = {
    default = 0,
    min = 0,
    desc = "Times in a row to continue a session whose turn failed on a temporary error, such as a rate limit, a timeout or a lost connection. 0 turns it off.",
  },
  delay_secs = {
    default = 30,
    min = 1,
    desc = "Seconds to wait before the first attempt. Each further attempt waits twice as long, up to 15 minutes.",
  },
})

if opts.max_attempts == 0 then
  return
end

local sessions = {}

local function forget(id)
  local s = sessions[id]
  if s and s.timer then
    s.timer:stop()
  end
  sessions[id] = nil
end

local function continue(id, s, message)
  s.timer = nil
  s.prompting = true
  local _, err = maki.session.prompt(PROMPT:format(message), { session = id })
  if err then
    forget(id)
    maki.ui.flash(NOT_SENT:format(err))
  end
end

maki.api.create_autocmd("TurnError", {
  callback = function(ev)
    local id = ev.data.session_id
    if not ev.data.retryable then
      forget(id)
      return
    end
    local s = sessions[id] or { attempts = 0 }
    sessions[id] = s
    if s.attempts >= opts.max_attempts then
      forget(id)
      maki.ui.flash(GAVE_UP:format(opts.max_attempts))
      return
    end
    local delay = math.min(opts.delay_secs * 2 ^ s.attempts, MAX_DELAY_SECS)
    s.attempts += 1
    s.timer = maki.defer_fn(function()
      continue(id, s, ev.data.message)
    end, delay * 1000)
    maki.ui.flash(WAITING:format(delay, s.attempts, opts.max_attempts))
  end,
})

-- A turn this plugin did not start means someone else took over, so the wait is
-- off and the count starts again.
maki.api.create_autocmd("TurnStart", {
  callback = function(ev)
    local s = sessions[ev.data.session_id]
    if s and s.prompting then
      s.prompting = false
    else
      forget(ev.data.session_id)
    end
  end,
})

maki.api.create_autocmd({ "TurnEnd", "SessionEnd" }, {
  callback = function(ev)
    forget(ev.data.session_id)
  end,
})
