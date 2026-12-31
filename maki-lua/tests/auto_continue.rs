//! The built-in auto_continue plugin: which failed turns it continues, how
//! long it waits, and what calls it off.

use std::sync::Arc;
use std::time::Duration;

use maki_agent::tools::ToolRegistry;
use maki_lua::test_support::{BundledLoad, fire_autocmd, load_source_as_bundled, wait_next};
use maki_lua::{PluginHost, SessionRequest, UiAction};
use serde_json::{Map, Value, json};
use test_case::test_case;
use tokio::sync::mpsc::UnboundedReceiver;

const PLUGIN: &str = "auto_continue";
const SOURCE: &str = include_str!("../../plugins/auto_continue/init.lua");
const SESSION: &str = "session-x";
const FAILURE: &str = "server error (503)";
const TIMEOUT: Duration = Duration::from_secs(30);
const FIRE_TIMERS: &str = "TestFireTimers";
const SENTINEL: &str = "TestSentinel";
const SENTINEL_FLASH: &str = "sentinel";
const NO_PROMPT: &str = "the timer never prompted the session";
const NO_SENTINEL: &str = "the sentinel never flashed";
const DELAY_SECS: u64 = 400;
const MAX_ATTEMPTS: u64 = 3;

/// Timers fire on demand and each wait and prompt is flashed, so a test reads
/// what happened, in order, without any real waiting.
const FAKE_CLOCK: &str = r#"
local timers = {}
maki.defer_fn = function(callback, ms)
  maki.ui.flash("wait " .. ms)
  local timer = { callback = callback }
  function timer:stop()
    self.callback = nil
  end
  table.insert(timers, timer)
  return timer
end
maki.session.prompt = function(_, opts)
  maki.ui.flash("prompt " .. opts.session)
  return "started"
end
maki.api.create_autocmd("TestFireTimers", {
  callback = function()
    local due = timers
    timers = {}
    for _, timer in ipairs(due) do
      if timer.callback then
        timer.callback()
      end
    end
  end,
})
maki.api.create_autocmd("TestSentinel", {
  callback = function() maki.ui.flash("sentinel") end,
})
"#;

struct Fixture {
    host: PluginHost,
    ui: UnboundedReceiver<UiAction>,
}

impl Fixture {
    fn new(source: &str, max_attempts: u64) -> Self {
        let mut host = PluginHost::new(Arc::new(ToolRegistry::new())).unwrap();
        let ui = host.take_ui_action_rx().unwrap();
        let opts = Map::from_iter([
            ("max_attempts".to_owned(), json!(max_attempts)),
            ("delay_secs".to_owned(), json!(DELAY_SECS)),
        ]);
        let load = BundledLoad {
            opts,
            ..BundledLoad::default()
        };
        load_source_as_bundled(&host, PLUGIN, source, load).unwrap();
        Self { host, ui }
    }

    fn fake_clock(max_attempts: u64) -> Self {
        Self::new(&format!("{FAKE_CLOCK}\n{SOURCE}"), max_attempts)
    }

    fn fire(&self, event: &str, mut data: Value) {
        data["session_id"] = SESSION.into();
        fire_autocmd(&self.host.event_handle(), event, data);
    }

    fn fail(&self, retryable: bool) {
        self.fire(
            "TurnError",
            json!({ "message": FAILURE, "retryable": retryable }),
        );
    }

    /// The timer fires, the plugin prompts, and the turn it asked for starts.
    fn wait_out(&self) {
        self.fire(FIRE_TIMERS, json!({}));
        self.fire("TurnStart", json!({}));
    }

    /// The waits and prompts so far, without the notices for the user.
    fn steps(&mut self) -> Vec<String> {
        self.fire(SENTINEL, json!({}));
        let mut steps = Vec::new();
        loop {
            match wait_next(&mut self.ui, TIMEOUT).expect(NO_SENTINEL) {
                UiAction::Flash(text) if text == SENTINEL_FLASH => return steps,
                UiAction::Flash(text)
                    if text.starts_with("wait ") || text.starts_with("prompt ") =>
                {
                    steps.push(text);
                }
                _ => {}
            }
        }
    }
}

fn wait(secs: u64) -> String {
    format!("wait {}", secs * 1000)
}

fn prompt() -> String {
    format!("prompt {SESSION}")
}

#[test]
fn waits_grow_to_the_cap_and_the_attempts_run_out() {
    let mut fixture = Fixture::fake_clock(MAX_ATTEMPTS);
    for _ in 0..=MAX_ATTEMPTS {
        fixture.fail(true);
        fixture.wait_out();
    }
    assert_eq!(
        fixture.steps(),
        [
            wait(DELAY_SECS),
            prompt(),
            wait(2 * DELAY_SECS),
            prompt(),
            wait(900),
            prompt(),
        ]
    );
}

#[test_case(0, true ; "turned_off")]
#[test_case(MAX_ATTEMPTS, false ; "a_wait_cannot_help")]
fn leaves_the_session_alone(max_attempts: u64, retryable: bool) {
    let mut fixture = Fixture::fake_clock(max_attempts);
    fixture.fail(retryable);
    fixture.fire(FIRE_TIMERS, json!({}));
    assert_eq!(fixture.steps(), [] as [String; 0]);
}

#[test_case("TurnStart" ; "someone_else_prompted")]
#[test_case("SessionEnd" ; "session_ended")]
fn an_event_during_the_wait_calls_it_off(event: &str) {
    let mut fixture = Fixture::fake_clock(MAX_ATTEMPTS);
    fixture.fail(true);
    fixture.fire(event, json!({}));
    fixture.fire(FIRE_TIMERS, json!({}));
    assert_eq!(fixture.steps(), [wait(DELAY_SECS)]);
}

#[test]
fn a_finished_turn_starts_the_count_again() {
    let mut fixture = Fixture::fake_clock(1);
    fixture.fail(true);
    fixture.wait_out();
    fixture.fire("TurnEnd", json!({ "reason": "finished" }));
    fixture.fail(true);
    assert_eq!(
        fixture.steps(),
        [wait(DELAY_SECS), prompt(), wait(DELAY_SECS)]
    );
}

/// The one test on the real timer and the real `maki.session.prompt`.
#[test]
fn the_prompt_reaches_the_failed_session_and_names_the_error() {
    let source = SOURCE.replace("delay * 1000", "0");
    assert_ne!(source, SOURCE);
    let mut fixture = Fixture::new(&source, MAX_ATTEMPTS);
    fixture.fail(true);
    let (id, text) = loop {
        if let UiAction::Session {
            req: SessionRequest::Prompt { id, text },
            ..
        } = wait_next(&mut fixture.ui, TIMEOUT).expect(NO_PROMPT)
        {
            break (id, text);
        }
    };
    assert_eq!(id.as_deref(), Some(SESSION));
    assert!(text.contains(FAILURE), "{text}");
}
