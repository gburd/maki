//! Bridges maki's permission config to the optional [`maki_cedar`] engine.
//!
//! When `permissions.toml` sets `engine = "cedar"`, [`CedarBackend::build`]
//! produces the engine from a local policy file, a synced `cedar-agent`
//! store, or both. The result plugs into [`super::PermissionManager`] as an
//! extra decision source: a Cedar `forbid` denies, a `permit` allows, and no
//! match defers to maki's own rules and defaults.

use std::fs;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use maki_cedar::{AgentClient, AgentVerdict, CedarDecision, CedarEngine};
use maki_config::{CedarSettings, PolicyEngineKind};
use maki_storage::paths::expand_tilde;
use tracing::{info, warn};

/// How often to re-fetch from a `cedar-agent` when the config leaves it at 0.
const DEFAULT_SYNC_SECS: u64 = 300;
/// Wait after a failed fetch. Longer than [`AGENT_TIMEOUT`], so fetches never
/// overlap.
const RETRY_AFTER: Duration = Duration::from_secs(30);
const AGENT_TIMEOUT: Duration = Duration::from_secs(10);
const NO_AGENT_URL: &str = "`agent_per_call` needs an `agent_url`";
const NO_POLICY_SOURCE: &str = "neither `policy_file` nor `agent_url` is set";
const PARTIAL_POLICIES: &str = "Only the policies that did load apply";
const TOML_RULES_APPLY: &str = "The rules in `permissions.toml` apply instead";
const STILL_RETRYING: &str = ", and Maki keeps trying while you work";

/// Policies evaluated in process, re-synced from the agent on an interval.
pub struct LocalBackend {
    /// `None` until a policy set loads.
    engine: RwLock<Option<Arc<CedarEngine>>>,
    /// Present when an `agent_url` contributes policies.
    resync: Option<Resync>,
}

struct Resync {
    settings: CedarSettings,
    project: String,
    every: Duration,
    due: Mutex<Instant>,
}

/// The Cedar decision path wired into the permission manager.
pub enum CedarBackend {
    /// Policies evaluated in-process (local file and/or synced agent policies).
    Local(Arc<LocalBackend>),
    /// Every call asks a remote `cedar-agent` to decide.
    PerCall(Arc<AgentClient>),
}

impl CedarBackend {
    /// Wrap an already-built engine, for tests that inject a policy set.
    #[cfg(test)]
    pub(crate) fn from_engine(engine: Option<Arc<CedarEngine>>) -> Self {
        Self::Local(Arc::new(LocalBackend {
            engine: RwLock::new(engine),
            resync: None,
        }))
    }

    /// Build the backend selected by `settings`, or `None` when the builtin
    /// engine is in force. A policy source that fails is described in the
    /// second value, for the user to see: maki then goes by its own rules
    /// rather than failing closed on every tool.
    /// `project` (see [`maki_cedar::project_of`]) is sent as `context.project`
    /// with every decision, so policies can differ per project.
    pub fn build(settings: &CedarSettings, project: &str) -> (Option<Self>, Option<String>) {
        if settings.engine != PolicyEngineKind::Cedar {
            return (None, None);
        }
        if settings.agent_per_call {
            return match per_call(settings, project) {
                Ok(client) => (Some(Self::PerCall(Arc::new(client))), None),
                Err(fault) => (None, Some(describe(&[fault], false, false))),
            };
        }

        let Loaded { engine, faults } = load(settings, project);
        let retries = settings.agent_url.is_some();
        let fault = (!faults.is_empty()).then(|| describe(&faults, engine.is_some(), retries));
        if engine.is_none() && !retries {
            return (None, fault);
        }
        info!(
            project,
            has_policies = engine.is_some(),
            "cedar: local policy evaluation active"
        );
        let every = Duration::from_secs(match settings.sync_interval_secs {
            0 => DEFAULT_SYNC_SECS,
            secs => secs,
        });
        let first_wait = if faults.is_empty() {
            every
        } else {
            RETRY_AFTER
        };
        let resync = retries.then(|| Resync {
            settings: settings.clone(),
            project: project.to_string(),
            every,
            due: Mutex::new(Instant::now() + first_wait),
        });
        let backend = Self::Local(Arc::new(LocalBackend {
            engine: RwLock::new(engine.map(Arc::new)),
            resync,
        }));
        (Some(backend), fault)
    }

    /// Decide one `(tool_key, scope)` pair, or `None` when Cedar has no policies
    /// to go by, so the rules in `permissions.toml` count again. `PerCall`
    /// blocks on the agent.
    pub fn decide(&self, tool_key: &str, scope: Option<&str>) -> Option<CedarDecision> {
        match self {
            Self::Local(local) => {
                local.refresh_when_due();
                Some(local.engine()?.decide(tool_key, scope))
            }
            Self::PerCall(client) => match client.is_authorized(tool_key, scope) {
                Ok(AgentVerdict::Allow) => Some(CedarDecision::Allow),
                Ok(AgentVerdict::Deny) => {
                    Some(CedarDecision::Deny("denied by cedar-agent".to_string()))
                }
                Ok(AgentVerdict::NoMatch) => Some(CedarDecision::NoDecision),
                Err(e) => {
                    warn!(error = %e, tool = tool_key, "cedar-agent query failed, deferring");
                    None
                }
            },
        }
    }
}

impl LocalBackend {
    fn engine(&self) -> Option<Arc<CedarEngine>> {
        self.engine
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// The fetch gets its own thread, because an agent that does not answer
    /// would otherwise hold up a tool call for the whole timeout.
    fn refresh_when_due(self: &Arc<Self>) {
        let Some(resync) = &self.resync else { return };
        {
            let mut due = resync.due.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            if now < *due {
                return;
            }
            *due = now + RETRY_AFTER;
        }
        let this = Arc::clone(self);
        thread::spawn(move || this.refresh());
    }

    /// Only a complete policy set replaces the current one. Half a set could be
    /// missing the `forbid` that an outage must not lift.
    fn refresh(&self) {
        let Some(resync) = &self.resync else { return };
        let Loaded { engine, faults } = load(&resync.settings, &resync.project);
        let (Some(engine), []) = (engine, faults.as_slice()) else {
            warn!("cedar: re-sync failed, keeping the current policy set");
            return;
        };
        *self.engine.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(engine));
        *resync.due.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now() + resync.every;
        info!("cedar: re-synced policies from agent");
    }
}

fn describe(faults: &[String], has_policies: bool, retries: bool) -> String {
    let consequence = if has_policies {
        PARTIAL_POLICIES
    } else {
        TOML_RULES_APPLY
    };
    let retrying = if retries { STILL_RETRYING } else { "" };
    format!("Cedar: {}. {consequence}{retrying}.", faults.join("; "))
}

fn per_call(settings: &CedarSettings, project: &str) -> Result<AgentClient, String> {
    let url = settings.agent_url.as_deref().ok_or(NO_AGENT_URL)?;
    let client = client(settings, url).map_err(|e| e.to_string())?;
    info!(url, "cedar: per-call authorization via cedar-agent");
    Ok(client.with_project(project))
}

fn client(settings: &CedarSettings, url: &str) -> Result<AgentClient, maki_cedar::CedarError> {
    let token = settings.agent_token_file.as_ref().and_then(|p| {
        let path = expand_tilde(p);
        match fs::read_to_string(&path) {
            Ok(s) => Some(s.trim().to_string()),
            Err(e) => {
                warn!(path = %path.display(), error = %e, "cedar: cannot read agent_token_file");
                None
            }
        }
    });
    Ok(AgentClient::new(url, AGENT_TIMEOUT)?.with_token(token))
}

/// A policy set and whatever kept it from being complete.
struct Loaded {
    engine: Option<CedarEngine>,
    faults: Vec<String>,
}

fn load(settings: &CedarSettings, project: &str) -> Loaded {
    let (policies, mut faults) = load_policies(settings);
    let engine = policies.and_then(|policies| {
        CedarEngine::from_source(&policies, load_schema(settings).as_deref())
            .map(|engine| engine.with_project(project))
            .inspect_err(|e| faults.push(format!("the policies do not compile: {e}")))
            .ok()
    });
    for fault in &faults {
        warn!(fault, "cedar: policy source failed");
    }
    Loaded { engine, faults }
}

/// Combine a local policy file with any policies synced from `cedar-agent`.
fn load_policies(settings: &CedarSettings) -> (Option<String>, Vec<String>) {
    let mut parts: Vec<String> = Vec::new();
    let mut faults: Vec<String> = Vec::new();

    if let Some(path) = &settings.policy_file {
        let path = expand_tilde(path);
        match fs::read_to_string(&path) {
            Ok(s) => parts.push(s),
            Err(e) => faults.push(format!("cannot read {}: {e}", path.display())),
        }
    }

    if let Some(url) = &settings.agent_url {
        match client(settings, url).and_then(|client| client.fetch_policies()) {
            Ok(s) => parts.push(s),
            Err(e) => faults.push(format!("no policies from {url}: {e}")),
        }
    }

    if parts.is_empty() && faults.is_empty() {
        faults.push(NO_POLICY_SOURCE.to_string());
    }
    ((!parts.is_empty()).then(|| parts.join("\n")), faults)
}

fn load_schema(settings: &CedarSettings) -> Option<String> {
    let path = expand_tilde(settings.schema_file.as_ref()?);
    match fs::read_to_string(&path) {
        Ok(s) => Some(s),
        Err(e) => {
            warn!(path = %path.display(), error = %e, "cedar: cannot read schema_file");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    const PROJECT: &str = "proj";
    const TOOL: &str = "bash";
    const FORBIDDEN: &str = "rm x";
    const PERMITTED: &str = "git status";
    const STORE_POLICIES: &str = r#"[{"id":"no-rm","content":"forbid(principal, action, resource == Tool::\"bash\") when { context.scope like \"rm *\" };"}]"#;
    const FILE_POLICY: &str = r#"permit(principal, action, resource == Tool::"bash") when { context.scope like "git *" };"#;
    const REQUEST_WAIT: Duration = Duration::from_secs(20);

    /// A policy store that answers 503 while `up` is false.
    struct Store {
        url: String,
        up: Arc<AtomicBool>,
        requests: Receiver<()>,
    }

    impl Store {
        fn start(up: bool) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let up = Arc::new(AtomicBool::new(up));
            let is_up = Arc::clone(&up);
            let (seen, requests) = channel();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                    while lines.next().is_some_and(|line| !line.unwrap().is_empty()) {}
                    let (status, body) = if is_up.load(Ordering::SeqCst) {
                        ("200 OK", STORE_POLICIES)
                    } else {
                        ("503 Service Unavailable", "")
                    };
                    write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                    if seen.send(()).is_err() {
                        return;
                    }
                }
            });
            Self { url, up, requests }
        }

        fn settings(&self, policy_file: Option<PathBuf>) -> CedarSettings {
            CedarSettings {
                engine: PolicyEngineKind::Cedar,
                agent_url: Some(self.url.clone()),
                policy_file,
                ..CedarSettings::default()
            }
        }
    }

    fn local(backend: Option<CedarBackend>) -> Arc<LocalBackend> {
        match backend {
            Some(CedarBackend::Local(local)) => local,
            Some(CedarBackend::PerCall(_)) | None => panic!("expected a local backend"),
        }
    }

    fn denies(local: &Arc<LocalBackend>) -> bool {
        matches!(
            CedarBackend::Local(Arc::clone(local)).decide(TOOL, Some(FORBIDDEN)),
            Some(CedarDecision::Deny(_))
        )
    }

    #[test]
    fn a_store_that_is_down_at_startup_is_reported_and_picked_up_later() {
        let store = Store::start(false);
        let (backend, fault) = CedarBackend::build(&store.settings(None), PROJECT);
        let fault = fault.unwrap();
        assert!(fault.contains(&store.url), "{fault}");
        assert!(fault.contains(TOML_RULES_APPLY), "{fault}");
        assert!(fault.contains(STILL_RETRYING), "{fault}");
        let local = local(backend);
        assert!(local.engine().is_none());

        store.up.store(true, Ordering::SeqCst);
        local.refresh();
        assert!(denies(&local));
    }

    #[test]
    fn an_outage_does_not_lift_what_the_store_forbids() {
        let dir = tempfile::tempdir().unwrap();
        let policy_file = dir.path().join("local.cedar");
        fs::write(&policy_file, FILE_POLICY).unwrap();
        let store = Store::start(true);
        let (backend, fault) = CedarBackend::build(&store.settings(Some(policy_file)), PROJECT);
        assert_eq!(fault, None);
        let local = local(backend);
        assert!(denies(&local));

        store.up.store(false, Ordering::SeqCst);
        local.refresh();
        assert!(denies(&local));
    }

    #[test]
    fn a_local_file_counts_while_the_store_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let policy_file = dir.path().join("local.cedar");
        fs::write(&policy_file, FILE_POLICY).unwrap();
        let store = Store::start(false);
        let (backend, fault) = CedarBackend::build(&store.settings(Some(policy_file)), PROJECT);
        assert!(fault.unwrap().contains(PARTIAL_POLICIES));
        assert!(matches!(
            backend.unwrap().decide(TOOL, Some(PERMITTED)),
            Some(CedarDecision::Allow)
        ));
    }

    #[test]
    fn a_check_starts_a_refresh_once_it_is_due() {
        let store = Store::start(false);
        let local = local(CedarBackend::build(&store.settings(None), PROJECT).0);
        store.requests.recv_timeout(REQUEST_WAIT).unwrap();

        denies(&local);
        assert!(store.requests.try_recv().is_err(), "not due yet");

        *local.resync.as_ref().unwrap().due.lock().unwrap() = Instant::now();
        denies(&local);
        store.requests.recv_timeout(REQUEST_WAIT).unwrap();
    }

    #[test]
    fn per_call_without_a_url_is_reported() {
        let settings = CedarSettings {
            engine: PolicyEngineKind::Cedar,
            agent_per_call: true,
            ..CedarSettings::default()
        };
        let (backend, fault) = CedarBackend::build(&settings, PROJECT);
        assert!(backend.is_none());
        assert!(fault.unwrap().contains(NO_AGENT_URL));
    }
}
