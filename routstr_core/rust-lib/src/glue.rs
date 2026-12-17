//! Logos glue for `routstr_core`: an AI Gateway connector (`ai-connector/1`) that answers
//! through a Routstr node, paid per answer with Cashu e-cash, over Tor.
//!
//! Only AI Gateway (`ai_gateway_core`) may call it, plus callers listed in callers.json in the
//! module's directory (`{ "modules": [...], "allowHost": true }`, for tests). Replies are JSON
//! strings, `{ ok, ... }` or `{ ok: false, error }`.
//!
//! Nothing that waits for another module runs on the dispatching thread: their replies arrive
//! on it. Chats run as jobs; the grant, the allowance and the model list are kept fresh by a
//! worker, and `describe`/`models` answer from what it last saw.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use logos_rust_sdk::{AboutToUnload, LogosCaller, LogosModuleSDK, Shutdown};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::engine::{now_ms, Answer, Config, Deps, Engine};

pub const GATEWAY: &str = "ai_gateway_core";

pub trait RoutstrCoreModule: Send + Sync + 'static {
    /// `{ ok, protocol: "ai-connector/1", name, privacy, ready, setup: [{ label, value?, help }],
    /// note, stats }`.
    fn describe(&self) -> String;
    /// `{ ok, models: [{ id, name, privacy, price, unit }] }`.
    fn models(&self) -> String;
    /// Starts an OpenAI-style chat request (text messages and tool calls; whole answers). `{ ok, job }`.
    fn chat(&self, request: String) -> String;
    /// `{ ok, state: running }`, then `{ ok, state: done, result: { response, cost, fair,
    /// overcharged } }` or `{ ok, state: failed, error }`.
    fn job(&self, job: String) -> String;
    /// Drops interest in a job (a request already paid still settles). `{ ok }`.
    fn cancel(&self, job: String) -> String;
    /// Checks again now: the grant, the node, change left over. A job.
    fn refresh(&self) -> String;
    /// Changes settings (the `settings` describe() lists, by key): `{ ok, settings }` or
    /// `{ ok: false, error }`. Saved at once; in use as soon as no request is running.
    fn configure(&self, settings: String) -> String;

    fn on_context_ready(&self, _ctx: &RustModuleContext) {}
}

#[allow(dead_code)] // Read by logos-lidl-gen, which generates the emitters.
pub trait RoutstrCoreModuleEvents {
    /// The connector's readiness or stats changed.
    fn changed(&self, what: String);
}

include!(concat!(env!("CARGO_MANIFEST_DIR"), "/generated/provider_gen.rs"));

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Callers {
    #[serde(default)]
    modules: Vec<String>,
    #[serde(default)]
    allow_host: bool,
}

#[derive(Clone)]
struct Job {
    owner: String,
    state: &'static str,
    result: Value,
    error: Option<String>,
    at: u64,
    /// Its thread is still working (a cancelled job may still hold a paid request).
    alive: bool,
}

type Eng = Engine<Shared>;

#[derive(Default)]
pub struct RoutstrCoreImpl {
    engine: Arc<RwLock<Option<Arc<Eng>>>>,
    /// Held (shared) by every chat and refresh while it runs; taken alone to swap in an engine
    /// with new settings, so two engines never write the payment records at once.
    gate: Arc<RwLock<()>>,
    /// Settings saved but not in use yet (a request was running), numbered so a newer change
    /// made while one is being applied isn't lost.
    pending: Arc<std::sync::Mutex<Option<(u64, Config)>>>,
    dir: OnceLock<PathBuf>,
    callers: std::sync::Mutex<Callers>,
    jobs: Arc<std::sync::Mutex<HashMap<String, Job>>>,
    kick: OnceLock<std::sync::mpsc::Sender<()>>,
    kicked: std::sync::atomic::AtomicU64,
}

fn err(e: &str) -> String {
    json!({ "ok": false, "error": e }).to_string()
}

fn ok(mut v: Value) -> String {
    if !v.is_object() {
        v = json!({ "result": v });
    }
    v["ok"] = true.into();
    v.to_string()
}

fn random_id() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("os randomness");
    hex::encode(b)
}

impl RoutstrCoreImpl {
    fn who(&self) -> Option<String> {
        let c = self.callers.lock().unwrap();
        match logos_rust_sdk::current_caller() {
            LogosCaller::Module { name, .. } if name == GATEWAY || c.modules.contains(&name) => Some(name),
            LogosCaller::HostAnchor if c.allow_host => Some("host".into()),
            other => {
                eprintln!("[routstr] refused a call from {}", other.describe_for_human());
                None
            }
        }
    }

    fn engine(&self) -> Result<Arc<Eng>, String> {
        current(&self.engine)
    }

    /// Runs `f` on the engine in use, holding the gate: a settings change waits for it.
    fn gated<T>(slot: &Arc<RwLock<Option<Arc<Eng>>>>, gate: &Arc<RwLock<()>>, f: impl FnOnce(&Eng) -> Result<T, String>) -> Result<T, String> {
        let _g = gate.read().unwrap_or_else(|p| p.into_inner());
        let e = current(slot)?;
        f(&e)
    }

    /// `f` gets a check that turns true once the caller cancelled the job.
    fn job_start(&self, owner: &str, f: impl FnOnce(&dyn Fn() -> bool) -> Result<Value, String> + Send + 'static) -> String {
        let id = random_id();
        let jobs = self.jobs.clone();
        {
            let mut j = jobs.lock().unwrap();
            let cutoff = now_ms().saturating_sub(3_600_000);
            j.retain(|_, x| x.alive || x.at > cutoff);
            if j.values().filter(|x| x.alive).count() >= 8 {
                return err("busy: too many requests at once");
            }
            j.insert(id.clone(), Job { owner: owner.into(), state: "running", result: Value::Null, error: None, at: now_ms(), alive: true });
        }
        let jid = id.clone();
        std::thread::spawn(move || {
            let (cj, cid) = (jobs.clone(), jid.clone());
            let cancelled = move || cj.lock().unwrap().get(&cid).is_some_and(|x| x.state == "cancelled");
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&cancelled))).unwrap_or_else(|_| Err("internal error".into()));
            if let Some(j) = jobs.lock().unwrap().get_mut(&jid) {
                j.at = now_ms();
                j.alive = false;
                match r {
                    Ok(v) => {
                        j.state = if j.state == "cancelled" { "cancelled" } else { "done" };
                        j.result = v;
                    }
                    Err(e) => {
                        if j.state != "cancelled" {
                            j.state = "failed";
                        }
                        j.error = Some(e);
                    }
                }
            }
            emit_changed("stats");
        });
        ok(json!({ "job": id }))
    }
}

impl RoutstrCoreModule for RoutstrCoreImpl {
    fn describe(&self) -> String {
        if self.who().is_none() {
            return err("not authorized");
        }
        match self.engine() {
            Ok(e) => {
                let mut d = e.describe();
                if let Some((_, p)) = self.pending.lock().unwrap().as_ref() {
                    d["settings"] = p.settings();
                }
                // Not ready yet (waiting for the user in Cashu Wallet, say): look again now rather than at the
                // next timer, so the gateway's card follows within seconds. At most every 5 s.
                if d["ready"] != true {
                    let now = now_ms();
                    let last = self.kicked.load(std::sync::atomic::Ordering::Relaxed);
                    if now.saturating_sub(last) > 5_000 {
                        self.kicked.store(now, std::sync::atomic::Ordering::Relaxed);
                        if let Some(k) = self.kick.get() {
                            let _ = k.send(());
                        }
                    }
                }
                ok(d)
            }
            Err(e) => err(&e),
        }
    }

    fn models(&self) -> String {
        if self.who().is_none() {
            return err("not authorized");
        }
        match self.engine().and_then(|e| e.models()) {
            Ok(m) => ok(json!({ "models": m })),
            Err(e) => err(&e),
        }
    }

    fn chat(&self, request: String) -> String {
        let Some(who) = self.who() else { return err("not authorized") };
        let e = match self.engine() {
            Ok(e) => e,
            Err(x) => return err(&x),
        };
        let input: Value = match serde_json::from_str(&request) {
            Ok(v) => v,
            Err(x) => return err(&format!("request: {x}")),
        };
        // Refuse what can't leave before anything starts.
        if let Err(x) = crate::engine::outgoing(&input, e.cfg.default_max_tokens) {
            return err(&x);
        }
        let (slot, gate) = (self.engine.clone(), self.gate.clone());
        self.job_start(&who, move |c| Self::gated(&slot, &gate, |e| e.chat_cancellable(&input, c)))
    }

    fn job(&self, job: String) -> String {
        let Some(who) = self.who() else { return err("not authorized") };
        let j = self.jobs.lock().unwrap().get(&job).cloned();
        match j {
            Some(j) if j.owner == who => match j.state {
                "running" => ok(json!({ "state": "running" })),
                "done" => ok(json!({ "state": "done", "result": j.result })),
                "cancelled" => ok(json!({ "state": "cancelled" })),
                _ => ok(json!({ "state": "failed", "error": j.error })),
            },
            _ => err("no such job"),
        }
    }

    fn cancel(&self, job: String) -> String {
        let Some(who) = self.who() else { return err("not authorized") };
        let mut m = self.jobs.lock().unwrap();
        match m.get_mut(&job) {
            Some(j) if j.owner == who => {
                if j.state == "running" {
                    j.state = "cancelled";
                }
                ok(json!({}))
            }
            _ => err("no such job"),
        }
    }

    fn refresh(&self) -> String {
        let Some(who) = self.who() else { return err("not authorized") };
        if let Err(x) = self.engine() {
            return err(&x);
        }
        let (slot, gate) = (self.engine.clone(), self.gate.clone());
        self.job_start(&who, move |_| {
            let ready = Self::gated(&slot, &gate, |e| Ok(e.refresh()))?;
            emit_changed("ready");
            Ok(json!({ "ready": ready }))
        })
    }

    fn configure(&self, settings: String) -> String {
        if self.who().is_none() {
            return err("not authorized");
        }
        let (e, dir) = match (self.engine(), self.dir.get()) {
            (Ok(e), Some(d)) => (e, d.clone()),
            _ => return err("starting"),
        };
        let v: Value = match serde_json::from_str(&settings) {
            Ok(v) => v,
            Err(x) => return err(&format!("settings: {x}")),
        };
        let mut pending = self.pending.lock().unwrap();
        let (n, base) = pending.clone().map(|(n, c)| (n + 1, c)).unwrap_or_else(|| (1, e.cfg.clone()));
        let c = match base.with_settings(&v) {
            Ok(c) => c,
            Err(x) => return err(&x),
        };
        if let Err(x) = save_config(&dir, &c) {
            return err(&format!("could not save the settings: {x}"));
        }
        let shown = c.settings();
        *pending = Some((n, c));
        drop(pending);
        if let Some(k) = self.kick.get() {
            let _ = k.send(());
        }
        emit_changed("settings");
        ok(json!({ "settings": shown }))
    }

    fn on_context_ready(&self, ctx: &RustModuleContext) {
        let dir = std::path::PathBuf::from(&ctx.instance_persistence_path);
        let callers = std::fs::read_to_string(dir.join("callers.json")).ok();
        *self.callers.lock().unwrap() = callers.and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        // config.json beside the state changes the defaults (node, mint, limits).
        let cfg: Config = std::fs::read_to_string(dir.join("config.json")).ok().and_then(|t| serde_json::from_str(&t).map_err(|e| eprintln!("[routstr] config.json: {e}")).ok()).unwrap_or_default();
        let _ = self.dir.set(dir.clone());
        let deps = Shared::default();
        match Engine::open(deps.clone(), cfg, dir.join("state.json")) {
            Ok(e) => {
                *self.engine.write().unwrap() = Some(Arc::new(e));
                let (tx, rx) = std::sync::mpsc::channel::<()>();
                let _ = self.kick.set(tx);
                let (slot, gate, pending) = (self.engine.clone(), self.gate.clone(), self.pending.clone());
                // The host refuses calls to other modules from inside this hook: start a moment later.
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_secs(3));
                    loop {
                        // New settings: once no request runs, an engine with them takes over (it
                        // reads the payment records the old one saved).
                        let next = pending.lock().unwrap().clone();
                        if let Some((n, cfg)) = next {
                            let _alone = gate.write().unwrap_or_else(|p| p.into_inner());
                            match Engine::open(deps.clone(), cfg, dir.join("state.json")) {
                                Ok(n) => {
                                    *slot.write().unwrap() = Some(Arc::new(n));
                                    eprintln!("[routstr] new settings in use");
                                }
                                Err(x) => eprintln!("[routstr] new settings: {x}"),
                            }
                            let mut p = pending.lock().unwrap();
                            if p.as_ref().is_some_and(|(m, _)| *m == n) {
                                *p = None;
                            }
                        }
                        let ready = Self::gated(&slot, &gate, |e| Ok(e.refresh())).unwrap_or(false);
                        emit_changed("ready");
                        let wait = if ready { Duration::from_secs(60) } else { Duration::from_secs(20) };
                        let _ = rx.recv_timeout(wait);
                    }
                });
            }
            Err(x) => eprintln!("[routstr] {x}"),
        }
    }
}

impl AboutToUnload for RoutstrCoreImpl {
    /// Every payment is in the wallet's own log; what a lost answer left is recovered by it.
    fn about_to_unload(&self) -> Shutdown {
        Shutdown::Synchronous
    }
}

#[no_mangle]
pub extern "Rust" fn logos_module_install() {
    logos_install!(RoutstrCoreImpl);
}

fn current(slot: &RwLock<Option<Arc<Eng>>>) -> Result<Arc<Eng>, String> {
    slot.read().unwrap_or_else(|p| p.into_inner()).clone().ok_or_else(|| "starting".to_string())
}

/// config.json, written whole and replaced at once (it is read at every start).
fn save_config(dir: &std::path::Path, c: &Config) -> Result<(), String> {
    let f = dir.join("config.json");
    let tmp = dir.join("config.json.tmp");
    let body = serde_json::to_vec_pretty(c).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &f).map_err(|e| e.to_string())
}

/// One set of module clients for every engine (a settings change opens a new engine).
#[derive(Clone, Default)]
pub struct Shared(Arc<Ipc>);

impl Deps for Shared {
    fn http(&self, method: &str, url: &str, headers: &[(String, String)], body: &[u8], isolation: &str) -> Result<Answer, String> {
        self.0.http(method, url, headers, body, isolation)
    }
    fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        self.0.wallet(method, args)
    }
}

/// The other modules, called asynchronously and waited for on this (worker) thread.
#[derive(Default)]
pub struct Ipc {
    sdk: OnceLock<LogosModuleSDK>,
    tor: OnceLock<tor_module::TorModuleClient>,
}

type Reply = std::sync::mpsc::SyncSender<Result<String, String>>;

fn answer(tx: Reply) -> impl FnOnce(Result<String, logos_rust_sdk::LogosError>) + Send + 'static {
    move |r| {
        let _ = tx.send(r.map_err(|e| e.to_string()));
    }
}

const CALL: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(250);
const TOR_REQUEST_MS: u64 = 180_000;

impl Ipc {
    /// One call; the reply (a JSON string) parsed, `{ ok: false }` made an error.
    fn call(&self, module: &str, method: &str, args: Vec<Value>) -> Result<Value, String> {
        let sdk = self.sdk.get_or_init(LogosModuleSDK::new);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        sdk.plugin(module).call_json_async_with_timeout(method, &Value::Array(args), CALL, move |r| {
            let _ = tx.send(r.map_err(|e| e.to_string()));
        });
        let v = rx.recv_timeout(CALL + Duration::from_millis(500)).map_err(|_| format!("{module} did not answer (is it installed?)"))??;
        let v = match v {
            Value::String(s) => serde_json::from_str(&s).map_err(|e| format!("{module}: {e}"))?,
            v => v,
        };
        if v["ok"] == false {
            return Err(v["error"].as_str().unwrap_or("refused").to_string());
        }
        Ok(v)
    }

    fn tor(&self, send: impl FnOnce(&tor_module::TorModuleClient, Reply)) -> Result<Value, String> {
        let client = self.tor.get_or_init(tor_module::TorModuleClient::new);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        send(client, tx);
        let reply = rx.recv_timeout(CALL + Duration::from_millis(500)).map_err(|_| "tor_module did not answer (is Tor installed?)".to_string())??;
        serde_json::from_str(&reply).map_err(|e| format!("tor_module: {e}"))
    }

    /// A call that may answer `{ job }`: waited for until done.
    fn call_job(&self, module: &str, method: &str, args: Vec<Value>, budget: Duration) -> Result<Value, String> {
        let v = self.call(module, method, args)?;
        let Some(job) = v["job"].as_str().map(str::to_string) else { return Ok(v) };
        let deadline = Instant::now() + budget;
        loop {
            std::thread::sleep(POLL);
            let j = self.call(module, "job", vec![json!(job)])?;
            match j["state"].as_str() {
                Some("running") if Instant::now() < deadline => continue,
                Some("running") => return Err(format!("{module}: {method} takes too long")),
                Some("done") => return Ok(j["result"].clone()),
                _ => return Err(j["error"].as_str().unwrap_or("failed").to_string()),
            }
        }
    }
}

impl Deps for Ipc {
    fn http(&self, method: &str, url: &str, headers: &[(String, String)], body: &[u8], isolation: &str) -> Result<Answer, String> {
        let spec = json!({
            "method": method, "url": url, "http2": false, "isolation": isolation, "timeoutMs": TOR_REQUEST_MS,
            "headers": headers.iter().map(|(k, v)| json!([k, v])).collect::<Vec<_>>(),
        });
        let id = match self.tor(|c, tx| c.request_async_with_timeout(&spec.to_string(), &body.to_vec(), CALL, answer(tx)))? {
            v if v["ok"] == true => v["request"].as_str().unwrap_or_default().to_string(),
            v => return Err(format!("Tor: {}", v["error"].as_str().unwrap_or("refused"))),
        };
        let deadline = Instant::now() + Duration::from_millis(TOR_REQUEST_MS + 10_000);
        // When we stop waiting, the request is stopped too: a paid POST must not go on after
        // the refund was asked for.
        let give_up = |why: String| {
            let _ = self.tor(|c, tx| c.cancel_async_with_timeout(&id, CALL, answer(tx)));
            Err(why)
        };
        let mut misses = 0;
        loop {
            if Instant::now() > deadline {
                return give_up("Tor: no answer in time".into());
            }
            std::thread::sleep(Duration::from_millis(100));
            // One failed poll is not a lost request: the POST is still running in tor_module.
            let v = match self.tor(|c, tx| c.response_async_with_timeout(&id, CALL, answer(tx))) {
                Ok(v) => {
                    misses = 0;
                    v
                }
                Err(e) => {
                    misses += 1;
                    if misses >= 5 {
                        return give_up(e);
                    }
                    std::thread::sleep(Duration::from_secs(1));
                    continue;
                }
            };
            if v["ok"] != true {
                return Err(format!("Tor: {}", v["error"].as_str().unwrap_or("refused")));
            }
            match v["state"].as_str() {
                Some("pending") => continue,
                Some("done") => {
                    let headers = v["headers"].as_array().map(|a| a.iter().filter_map(|h| Some((h[0].as_str()?.to_lowercase(), h[1].as_str()?.to_string()))).collect()).unwrap_or_default();
                    let b64 = v["body"].as_str().unwrap_or("");
                    if b64.len() > (crate::engine::MAX_ANSWER_BYTES / 3 + 1) * 4 {
                        return Err("Tor: the answer is too large".into());
                    }
                    let body = base64::engine::general_purpose::STANDARD.decode(b64).map_err(|e| format!("Tor: {e}"))?;
                    return Ok(Answer { status: v["status"].as_u64().unwrap_or(0) as u16, headers, body });
                }
                _ => return Err(format!("Tor: {}", v["error"].as_str().unwrap_or("failed"))),
            }
        }
    }

    fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
        self.call_job("cashu_wallet_module", method, args.to_vec(), Duration::from_secs(300))
    }
}
