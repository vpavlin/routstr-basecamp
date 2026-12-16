//! What a Routstr node does, apart from the Logos wiring (ADR 0001): answer the provider API
//! (`/v1/info`, `/v1/models`, `/v1/chat/completions` paid with `X-Cashu`, `/v1/balance/refund`),
//! price each answer, keep a few slots per model, and account for every payment.
//!
//! Payment rules:
//! - Nothing is taken before the request is known to be servable: the model exists, a slot is
//!   free, the token is from an accepted mint and covers the most the answer can cost.
//! - Each paid token is written down (by its hash) **before** it is swapped at the mint, and every
//!   later step is written down before the client hears of it. A token is never swapped twice.
//! - Change is made, and written down, before the answer goes out. Asking again at
//!   `/v1/balance/refund` with the paid token returns the same change token, so a lost answer
//!   never loses change.
//! - After a crash: a token that may or may not have been swapped is swapped again when its client
//!   asks for a refund (the wallet makes that repeatable), and given back in full; one that was
//!   swapped but not charged is owed back in full. "The mint says spent" never counts as "the
//!   node has the coins": the client may have spent them elsewhere.
//!
//! The mint, the AI Gateway, storage and the clock sit behind [`Deps`], so all of this is tested
//! with fakes here.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// The most tokens an answer may ask for, whatever a model allows.
pub const MAX_TOKENS: u64 = 32_768;
/// A request body larger than this is refused before anything else.
pub const MAX_BODY: usize = 1 << 20;
/// A price no sane node lists (sats per token or per request).
pub const MAX_PRICE: f64 = 1_000.0;

/// A model's price: sats per prompt token, per completion token, and per request.
#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Price {
    pub prompt: f64,
    pub completion: f64,
    #[serde(default)]
    pub request: f64,
}

impl Price {
    /// Whole sats, rounded up.
    pub fn cost(&self, prompt: u64, completion: u64) -> u64 {
        (prompt as f64 * self.prompt + completion as f64 * self.completion + self.request).ceil().max(0.0) as u64
    }
    fn valid(&self) -> bool {
        [self.prompt, self.completion, self.request].iter().all(|x| x.is_finite() && *x >= 0.0 && *x <= MAX_PRICE)
    }
}

/// One model the node sells.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelCfg {
    /// The id clients ask for.
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// What the node asks AI Gateway for (e.g. `ollama/qwen4`); the id when empty.
    #[serde(default)]
    pub target: String,
    pub price: Price,
    /// Answers in progress at once; more are turned away as busy, without payment.
    #[serde(default = "one")]
    pub slots: u32,
    /// The most tokens an answer may have.
    #[serde(default = "default_max_tokens")]
    pub max_tokens: u64,
}

fn one() -> u32 {
    1
}
fn default_max_tokens() -> u64 {
    4096
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Config {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Accepted mints, as their URLs.
    pub mints: Vec<String>,
    pub models: Vec<ModelCfg>,
    /// The least an answer costs, in sats.
    #[serde(default)]
    pub min_request: u64,
}

impl Config {
    pub fn check(&self) -> Result<(), String> {
        if self.mints.is_empty() {
            return Err("no accepted mint".into());
        }
        let mut seen = std::collections::BTreeSet::new();
        for m in &self.models {
            if m.id.is_empty() || m.id.len() > 128 || !m.id.bytes().all(|c| c.is_ascii_graphic()) {
                return Err(format!("bad model id {:?}", m.id));
            }
            if !seen.insert(&m.id) {
                return Err(format!("model {} listed twice", m.id));
            }
            if !m.price.valid() {
                return Err(format!("bad price for {}", m.id));
            }
            if m.slots == 0 {
                return Err(format!("{} has no slots", m.id));
            }
        }
        Ok(())
    }
    fn accepts(&self, mint: &str) -> bool {
        self.mints.iter().any(|m| norm(m) == norm(mint))
    }
}

fn norm(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// What a token says about itself, read without asking the mint.
#[derive(Debug, Clone, PartialEq)]
pub struct TokenInfo {
    pub mint: String,
    pub unit: String,
    pub amount: u64,
}

/// What the engine needs from the outside. Calls may block; the engine holds no lock across them.
pub trait Deps: Send + Sync {
    /// Reads a token's mint, unit and amount offline.
    fn inspect(&self, token: &str) -> Result<TokenInfo, String>;
    /// Swaps the token at its mint for coins the node holds; the amount received.
    ///
    /// Must be repeatable: called again for a token whose earlier swap went through (an answer
    /// lost, a crash), it returns that swap's amount again (the wallet writes the swap down
    /// before sending it and recovers its own outputs, NUT-09/13). `Err(Spent)` only when the
    /// coins were spent by someone else. Never decide "we swapped it" from "the mint says spent":
    /// the client may have spent it elsewhere since.
    fn redeem(&self, token: &str) -> Result<u64, RedeemError>;
    /// A token worth exactly `amount` at `mint`, from the coins the node holds.
    fn change(&self, mint: &str, amount: u64) -> Result<String, String>;
    /// Asks AI Gateway for an answer; an OpenAI chat completion with `usage`.
    fn infer(&self, target: &str, body: &Value) -> Result<Value, String>;
    /// Writes the ledger down (atomically).
    fn save(&self, ledger: &str) -> Result<(), String>;
    fn now_ms(&self) -> u64;
}

#[derive(Debug, Clone, PartialEq)]
pub enum RedeemError {
    Spent,
    Other(String),
}

/// Where one paid token stands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Payment {
    /// Written down, about to be swapped. After a crash: ask the mint.
    Redeeming { mint: String, amount: u64 },
    /// Swapped; the answer is being made. After a crash: owed back in full.
    Answering { mint: String, amount: u64 },
    /// Done: `cost` kept, `change` (a token, empty when none) given back.
    Charged { mint: String, amount: u64, cost: u64, change: String },
    /// `owed` is to be given back; making the token failed so far.
    Owed { mint: String, amount: u64, owed: u64 },
    /// Given back in full or in part as `token`.
    Refunded { mint: String, amount: u64, refunded: u64, token: String },
    /// The mint refused it (spent elsewhere, or never swapped and given up). Nothing held.
    Rejected { reason: String },
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    /// By the paid token's hash.
    pub payments: BTreeMap<String, Entry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Entry {
    pub at: u64,
    #[serde(flatten)]
    pub payment: Payment,
}

pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
}

impl Request<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim()).filter(|v| !v.is_empty())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    fn json(status: u16, v: Value) -> Response {
        Response { status, headers: vec![("content-type".into(), "application/json".into())], body: v.to_string().into_bytes() }
    }
    fn error(status: u16, kind: &str, code: &str, message: &str) -> Response {
        Response::json(status, json!({ "error": { "message": message, "type": kind, "code": code } }))
    }
    fn with(mut self, k: &str, v: String) -> Response {
        self.headers.push((k.into(), v));
        self
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
    pub fn value(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

pub fn token_id(token: &str) -> String {
    hex::encode(Sha256::digest(token.trim().as_bytes()))
}

/// A generous guess of the prompt's tokens (a token is rarely under three characters).
pub fn prompt_tokens(body: &Value) -> u64 {
    let chars = |v: &Value| -> u64 {
        match v {
            Value::Null => 0,
            Value::String(s) => s.chars().count() as u64,
            other => other.to_string().chars().count() as u64,
        }
    };
    let msgs = body["messages"].as_array().map_or(0, |ms| {
        ms.iter().map(|m| (chars(&m["content"]) + chars(&m["tool_calls"]) + chars(&m["name"])).div_ceil(3) + 8).sum::<u64>()
    });
    let defs = ["tools", "tool_choice", "response_format"].iter().map(|k| chars(&body[*k]).div_ceil(3)).sum::<u64>();
    msgs + defs + 16
}

pub struct Engine<D: Deps> {
    cfg: Config,
    deps: D,
    ledger: Mutex<Ledger>,
    busy: Mutex<BTreeMap<String, u32>>,
}

/// A slot held for one answer; given back when dropped.
struct Slot<'a> {
    busy: &'a Mutex<BTreeMap<String, u32>>,
    model: String,
}

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        if let Some(n) = self.busy.lock().unwrap().get_mut(&self.model) {
            *n = n.saturating_sub(1);
        }
    }
}

impl<D: Deps> Engine<D> {
    /// Starts from the saved ledger (if any) and settles what a crash left open.
    pub fn new(cfg: Config, deps: D, saved: Option<&str>) -> Result<Engine<D>, String> {
        cfg.check()?;
        let ledger = match saved {
            Some(s) if !s.trim().is_empty() => serde_json::from_str(s).map_err(|e| format!("ledger: {e}"))?,
            _ => Ledger::default(),
        };
        let e = Engine { cfg, deps, ledger: Mutex::new(ledger), busy: Mutex::new(BTreeMap::new()) };
        e.recover()?;
        Ok(e)
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn ledger(&self) -> String {
        serde_json::to_string(&*self.ledger.lock().unwrap()).unwrap_or_default()
    }

    fn put(&self, id: &str, payment: Payment) -> Result<(), String> {
        let text = {
            let mut l = self.ledger.lock().unwrap();
            l.payments.insert(id.to_string(), Entry { at: self.deps.now_ms(), payment });
            serde_json::to_string(&*l).map_err(|e| e.to_string())?
        };
        self.deps.save(&text)
    }

    fn get(&self, id: &str) -> Option<Payment> {
        self.ledger.lock().unwrap().payments.get(id).map(|e| e.payment.clone())
    }

    /// What a crash left open. The tokens themselves aren't kept, so a `Redeeming` entry can
    /// only be settled when its client comes back to `/v1/balance/refund` with the token; until
    /// then it stays as it is. `Answering` becomes owed in full.
    fn recover(&self) -> Result<(), String> {
        let open: Vec<(String, Payment)> = self.ledger.lock().unwrap().payments.iter().filter(|(_, e)| matches!(e.payment, Payment::Answering { .. })).map(|(k, e)| (k.clone(), e.payment.clone())).collect();
        for (id, p) in open {
            if let Payment::Answering { mint, amount } = p {
                self.put(&id, Payment::Owed { mint, amount, owed: amount })?;
            }
        }
        Ok(())
    }

    pub fn handle(&self, req: &Request) -> Response {
        if req.body.len() > MAX_BODY {
            return Response::error(413, "invalid_request_error", "body_too_large", "the request is too large");
        }
        match (req.method, req.path.split('?').next().unwrap_or("")) {
            ("GET", "/v1/info") => self.info(),
            ("GET", "/v1/models") => self.models(),
            ("POST", "/v1/chat/completions") => self.chat(req),
            ("POST", "/v1/balance/refund") => self.refund(req),
            _ => Response::error(404, "invalid_request_error", "not_found", "no such endpoint"),
        }
    }

    fn info(&self) -> Response {
        Response::json(200, json!({
            "name": self.cfg.name, "description": self.cfg.description, "version": env!("CARGO_PKG_VERSION"),
            "mints": self.cfg.mints, "models": self.cfg.models.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
        }))
    }

    fn models(&self) -> Response {
        let data: Vec<Value> = self.cfg.models.iter().map(|m| json!({
            "id": m.id, "name": if m.name.is_empty() { &m.id } else { &m.name }, "enabled": true,
            "architecture": { "input_modalities": ["text"], "output_modalities": ["text"] },
            "top_provider": { "max_completion_tokens": m.max_tokens.min(MAX_TOKENS) },
            "sats_pricing": { "prompt": m.price.prompt, "completion": m.price.completion, "request": m.price.request,
                              "max_cost": m.price.cost(0, m.max_tokens.min(MAX_TOKENS)).max(self.cfg.min_request) },
        })).collect();
        Response::json(200, json!({ "object": "list", "data": data }))
    }

    fn take_slot(&self, model: &ModelCfg) -> Option<Slot<'_>> {
        let mut b = self.busy.lock().unwrap();
        let n = b.entry(model.id.clone()).or_insert(0);
        if *n >= model.slots {
            return None;
        }
        *n += 1;
        Some(Slot { busy: &self.busy, model: model.id.clone() })
    }

    fn chat(&self, req: &Request) -> Response {
        let mut body: Value = match serde_json::from_slice(req.body) {
            Ok(v @ Value::Object(_)) => v,
            _ => return Response::error(400, "invalid_request_error", "bad_json", "the body must be a JSON object"),
        };
        let Some(model) = body["model"].as_str().and_then(|id| self.cfg.models.iter().find(|m| m.id == id)).cloned() else {
            return Response::error(404, "invalid_request_error", "model_not_found", "this node doesn't serve that model");
        };
        if body["stream"].as_bool() == Some(true) {
            return Response::error(400, "invalid_request_error", "stream_unsupported", "this node doesn't stream answers yet; ask without stream");
        }
        if !body["messages"].is_array() {
            return Response::error(400, "invalid_request_error", "bad_messages", "messages must be a list");
        }
        // The answer may not be longer than the model allows; the client's limit counts when lower.
        let cap = model.max_tokens.min(MAX_TOKENS);
        let asked = ["max_tokens", "max_completion_tokens"].iter().find_map(|k| body[*k].as_u64()).unwrap_or(cap).clamp(1, cap);
        body["max_tokens"] = asked.into();
        if let Some(o) = body.as_object_mut() {
            o.remove("max_completion_tokens");
            o.insert("stream".into(), false.into());
        }
        let need = model.price.cost(prompt_tokens(&body), asked).max(self.cfg.min_request);

        // Busy is answered before payment: the client loses nothing and goes elsewhere.
        let Some(_slot) = self.take_slot(&model) else {
            return Response::error(429, "rate_limit_error", "node_busy", "every slot for this model is busy; try another node or later").with("retry-after", "5".into());
        };
        let Some(token) = req.header("x-cashu").map(str::to_string) else {
            return Response::error(401, "authentication_error", "payment_missing", "pay with a Cashu token in the X-Cashu header");
        };
        let info = match self.deps.inspect(&token) {
            Ok(i) => i,
            Err(e) => return Response::error(400, "invalid_request_error", "bad_token", &format!("the Cashu token can't be read: {e}")),
        };
        if !self.cfg.accepts(&info.mint) {
            return Response::error(400, "invalid_request_error", "untrusted_mint", "this node doesn't take coins from that mint; see /v1/info");
        }
        if info.unit != "sat" {
            return Response::error(400, "invalid_request_error", "unsupported_unit", "this node takes sat tokens only");
        }
        if info.amount < need {
            return Response::json(402, json!({ "detail": {
                "reason": "Insufficient balance", "type": "minimum_balance_required", "model": model.id,
                "amount_required_msat": need.saturating_mul(1000), "balance_msat": info.amount.saturating_mul(1000),
            }}));
        }

        let id = token_id(&token);
        // One use per token, decided under the lock before anything reaches the mint.
        {
            let mut l = self.ledger.lock().unwrap();
            if l.payments.contains_key(&id) {
                return Response::error(409, "invalid_request_error", "token_used", "this token was already used here; to get change back, ask /v1/balance/refund");
            }
            l.payments.insert(id.clone(), Entry { at: self.deps.now_ms(), payment: Payment::Redeeming { mint: info.mint.clone(), amount: info.amount } });
            let text = serde_json::to_string(&*l).unwrap_or_default();
            drop(l);
            if let Err(e) = self.deps.save(&text) {
                self.ledger.lock().unwrap().payments.remove(&id);
                return Response::error(503, "node_error", "ledger_unavailable", &format!("the node can't take payments right now: {e}"));
            }
        }
        let received = match self.deps.redeem(&token) {
            Ok(n) => n,
            Err(RedeemError::Spent) => {
                let _ = self.put(&id, Payment::Rejected { reason: "spent".into() });
                return Response::error(400, "invalid_request_error", "token_spent", "the mint says this token was already spent");
            }
            Err(RedeemError::Other(e)) => {
                // Unknown whether the swap happened: stays Redeeming until the client asks for a refund.
                return Response::error(503, "node_error", "mint_unreachable", &format!("the mint didn't answer; if it took the token, /v1/balance/refund with the same token gives it back ({e})"));
            }
        };
        // The mint's word counts, not the token's claim (fees may take a little).
        let amount = received.min(info.amount);
        if let Err(e) = self.put(&id, Payment::Answering { mint: info.mint.clone(), amount }) {
            eprintln!("[routstr_node] ledger: {e}");
        }

        let answer = self.deps.infer(if model.target.is_empty() { &model.id } else { &model.target }, &body);
        let answer = match answer {
            Ok(a) if a["choices"].is_array() => a,
            Ok(_) | Err(_) => {
                let why = answer.err().unwrap_or_else(|| "no answer".into());
                return self.give_back(&id, &info.mint, amount, amount, |token| {
                    let mut e = json!({ "error": { "message": format!("the model couldn't answer: {why}"), "type": "upstream_error", "code": "upstream_failed" } });
                    if let Some(t) = token {
                        e["error"]["refund_token"] = t.into();
                    }
                    Response::json(502, e)
                });
            }
        };

        let u = &answer["usage"];
        let cost = match (u["prompt_tokens"].as_u64(), u["completion_tokens"].as_u64()) {
            (Some(p), Some(c)) => model.price.cost(p, c).max(self.cfg.min_request),
            // No counts: the most it could have cost, as the client agreed to.
            _ => need,
        }
        .min(amount);
        let owed = amount - cost;
        let change = if owed == 0 {
            Ok(String::new())
        } else {
            self.deps.change(&info.mint, owed)
        };
        let change = match change {
            Ok(c) => c,
            Err(e) => {
                eprintln!("[routstr_node] change: {e}");
                let _ = self.put(&id, Payment::Owed { mint: info.mint.clone(), amount, owed });
                return Response::json(200, answer).with("x-routstr-cost", cost.to_string()).with("x-routstr-change-pending", owed.to_string());
            }
        };
        if let Err(e) = self.put(&id, Payment::Charged { mint: info.mint.clone(), amount, cost, change: change.clone() }) {
            eprintln!("[routstr_node] ledger: {e}");
        }
        let mut r = Response::json(200, answer).with("x-routstr-cost", cost.to_string());
        if !change.is_empty() {
            r = r.with("x-cashu", change);
        }
        r
    }

    /// Gives `owed` back as a token; written down either way. `respond` gets the token, if made.
    fn give_back(&self, id: &str, mint: &str, amount: u64, owed: u64, respond: impl FnOnce(Option<String>) -> Response) -> Response {
        match self.deps.change(mint, owed) {
            Ok(t) => {
                let _ = self.put(id, Payment::Refunded { mint: mint.into(), amount, refunded: owed, token: t.clone() });
                respond(Some(t))
            }
            Err(e) => {
                eprintln!("[routstr_node] refund: {e}");
                let _ = self.put(id, Payment::Owed { mint: mint.into(), amount, owed });
                respond(None)
            }
        }
    }

    /// The client shows the token it paid with and gets back what it is owed. Asking twice
    /// gives the same token.
    fn refund(&self, req: &Request) -> Response {
        let Some(token) = req.header("x-cashu").map(str::to_string) else {
            return Response::error(401, "authentication_error", "payment_missing", "show the token you paid with in the X-Cashu header");
        };
        let id = token_id(&token);
        let back = |t: &str| {
            let r = Response::json(200, json!({ "token": t }));
            if t.is_empty() { r } else { r.with("x-cashu", t.to_string()) }
        };
        match self.get(&id) {
            None | Some(Payment::Rejected { .. }) => Response::error(404, "invalid_request_error", "unknown_token", "nothing is owed for this token"),
            Some(Payment::Charged { change, .. }) => back(&change),
            Some(Payment::Refunded { token, .. }) => back(&token),
            Some(Payment::Answering { .. }) => Response::error(409, "invalid_request_error", "in_progress", "the answer for this token is still being made"),
            Some(Payment::Owed { mint, amount, owed }) => {
                self.give_back(&id, &mint, amount, owed, |t| match t { Some(t) => back(&t), None => Response::error(503, "node_error", "change_failed", "the change can't be made right now; ask again later") })
            }
            // The swap's outcome is unknown: do it again (repeatable). If it went through, now or
            // before, the node holds the coins and nothing was answered: all of it back. If the
            // coins were spent by someone else, the client spent them: nothing is owed.
            Some(Payment::Redeeming { mint, amount }) => match self.deps.redeem(&token) {
                Ok(n) => {
                    let n = n.min(amount);
                    self.give_back(&id, &mint, n, n, |t| match t { Some(t) => back(&t), None => Response::error(503, "node_error", "change_failed", "the refund can't be made right now; ask again later") })
                }
                Err(RedeemError::Spent) => {
                    let _ = self.put(&id, Payment::Rejected { reason: "spent elsewhere".into() });
                    Response::error(404, "invalid_request_error", "unknown_token", "nothing is owed for this token")
                }
                Err(RedeemError::Other(e)) => Response::error(503, "node_error", "mint_unreachable", &format!("the mint didn't answer; ask again later ({e})")),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    /// A token is `tok:<mint>:<amount>:<nonce>`. The fake mint remembers what it swapped.
    #[derive(Default)]
    struct Fake {
        /// Swapped by this node (a repeat returns the amount again).
        ours: Mutex<std::collections::BTreeSet<String>>,
        /// Spent by someone else.
        spent: Mutex<std::collections::BTreeSet<String>>,
        held: AtomicU64,
        saved: Mutex<String>,
        mint_down: Mutex<bool>,
        change_down: Mutex<bool>,
        answer: Mutex<Option<Result<Value, String>>>,
        n: AtomicU64,
        infer_calls: AtomicU64,
    }

    #[derive(Clone, Default)]
    struct F(Arc<Fake>);

    impl Deps for F {
        fn inspect(&self, token: &str) -> Result<TokenInfo, String> {
            let p: Vec<&str> = token.splitn(4, ':').collect();
            if p.len() != 4 || p[0] != "tok" {
                return Err("not a token".into());
            }
            Ok(TokenInfo { mint: p[1].replace('|', ":"), unit: "sat".into(), amount: p[2].parse().map_err(|_| "amount")? })
        }
        fn redeem(&self, token: &str) -> Result<u64, RedeemError> {
            if *self.0.mint_down.lock().unwrap() {
                return Err(RedeemError::Other("down".into()));
            }
            let a = self.inspect(token).unwrap().amount;
            if self.0.ours.lock().unwrap().contains(token) {
                return Ok(a);
            }
            if self.0.spent.lock().unwrap().contains(token) {
                return Err(RedeemError::Spent);
            }
            self.0.ours.lock().unwrap().insert(token.to_string());
            self.0.held.fetch_add(a, Ordering::SeqCst);
            Ok(a)
        }
        fn change(&self, mint: &str, amount: u64) -> Result<String, String> {
            if *self.0.change_down.lock().unwrap() {
                return Err("mint down".into());
            }
            let held = self.0.held.load(Ordering::SeqCst);
            if held < amount {
                return Err("not enough coins".into());
            }
            self.0.held.fetch_sub(amount, Ordering::SeqCst);
            Ok(format!("tok:{}:{amount}:c{}", mint.replace(':', "|"), self.0.n.fetch_add(1, Ordering::SeqCst)))
        }
        fn infer(&self, _target: &str, body: &Value) -> Result<Value, String> {
            self.0.infer_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(a) = self.0.answer.lock().unwrap().clone() {
                return a;
            }
            let max = body["max_tokens"].as_u64().unwrap();
            Ok(json!({ "choices": [{ "message": { "role": "assistant", "content": "Paris" } }], "usage": { "prompt_tokens": 100, "completion_tokens": max.min(50) } }))
        }
        fn save(&self, ledger: &str) -> Result<(), String> {
            *self.0.saved.lock().unwrap() = ledger.to_string();
            Ok(())
        }
        fn now_ms(&self) -> u64 {
            1
        }
    }

    const MINT: &str = "https://mint.example";

    fn cfg(slots: u32) -> Config {
        Config {
            name: "Test node".into(),
            mints: vec![MINT.into()],
            models: vec![ModelCfg { id: "qwen4".into(), name: "Qwen 4".into(), target: "local/qwen4".into(), price: Price { prompt: 0.01, completion: 0.1, request: 1.0 }, slots, max_tokens: 1000 }],
            min_request: 2,
            ..Default::default()
        }
    }

    fn tok(amount: u64, nonce: &str) -> String {
        format!("tok:{}:{amount}:{nonce}", MINT.replace(':', "|"))
    }

    fn chat(e: &Engine<F>, token: Option<&str>, body: Value) -> Response {
        let headers: Vec<(String, String)> = token.map(|t| vec![("X-Cashu".to_string(), t.to_string())]).unwrap_or_default();
        let b = body.to_string();
        e.handle(&Request { method: "POST", path: "/v1/chat/completions", headers: &headers, body: b.as_bytes() })
    }

    fn refund(e: &Engine<F>, token: &str) -> Response {
        let headers = vec![("x-cashu".to_string(), token.to_string())];
        e.handle(&Request { method: "POST", path: "/v1/balance/refund", headers: &headers, body: b"" })
    }

    fn ask(max: u64) -> Value {
        json!({ "model": "qwen4", "messages": [{ "role": "user", "content": "capital of France?" }], "max_tokens": max })
    }

    fn amount_of(t: &str) -> u64 {
        t.split(':').nth(2).unwrap().parse().unwrap()
    }

    #[test]
    fn a_paid_answer_keeps_the_fair_cost_and_gives_the_rest_back() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let need = Price { prompt: 0.01, completion: 0.1, request: 1.0 }.cost(prompt_tokens(&ask(100)), 100);
        let r = chat(&e, Some(&tok(need, "a")), ask(100));
        assert_eq!(r.status, 200, "{:?}", r.value());
        let cost: u64 = r.header("x-routstr-cost").unwrap().parse().unwrap();
        assert_eq!(cost, (100.0f64 * 0.01 + 50.0 * 0.1 + 1.0).ceil() as u64);
        let change = r.header("x-cashu").unwrap();
        assert_eq!(amount_of(change), need - cost);
        // The node keeps exactly its cost.
        assert_eq!(f.0.held.load(Ordering::SeqCst), cost);
        // Asking for the change again gives the same token.
        assert_eq!(refund(&e, &tok(need, "a")).header("x-cashu"), Some(change));
    }

    #[test]
    fn too_little_is_refused_with_what_it_takes_and_nothing_is_swapped() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let r = chat(&e, Some(&tok(3, "a")), ask(1000));
        assert_eq!(r.status, 402);
        let need = r.value()["detail"]["amount_required_msat"].as_u64().unwrap();
        assert!(need > 3000);
        assert!(f.0.ours.lock().unwrap().is_empty());
        assert_eq!(f.0.infer_calls.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_busy_node_turns_requests_away_before_payment() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let m = e.config().models[0].clone();
        let held = e.take_slot(&m).unwrap();
        let r = chat(&e, Some(&tok(500, "a")), ask(100));
        assert_eq!(r.status, 429);
        assert_eq!(r.header("retry-after"), Some("5"));
        assert!(f.0.ours.lock().unwrap().is_empty());
        drop(held);
        assert_eq!(chat(&e, Some(&tok(500, "a")), ask(100)).status, 200);
    }

    #[test]
    fn a_token_is_used_once() {
        let f = F::default();
        let e = Engine::new(cfg(2), f.clone(), None).unwrap();
        assert_eq!(chat(&e, Some(&tok(500, "a")), ask(100)).status, 200);
        let again = chat(&e, Some(&tok(500, "a")), ask(100));
        assert_eq!(again.status, 409);
        assert_eq!(f.0.infer_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_token_spent_elsewhere_is_refused() {
        let f = F::default();
        f.0.spent.lock().unwrap().insert(tok(500, "a"));
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let r = chat(&e, Some(&tok(500, "a")), ask(100));
        assert_eq!(r.status, 400);
        assert_eq!(r.value()["error"]["code"], "token_spent");
        assert_eq!(f.0.infer_calls.load(Ordering::SeqCst), 0);
        assert_eq!(refund(&e, &tok(500, "a")).status, 404);
    }

    #[test]
    fn a_failed_model_gives_everything_back() {
        let f = F::default();
        *f.0.answer.lock().unwrap() = Some(Err("upstream 402".into()));
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let r = chat(&e, Some(&tok(500, "a")), ask(100));
        assert_eq!(r.status, 502);
        let t = r.value()["error"]["refund_token"].as_str().unwrap().to_string();
        assert_eq!(amount_of(&t), 500);
        assert_eq!(f.0.held.load(Ordering::SeqCst), 0);
        assert_eq!(refund(&e, &tok(500, "a")).header("x-cashu"), Some(t.as_str()));
    }

    #[test]
    fn change_that_could_not_be_made_is_claimed_later() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        *f.0.change_down.lock().unwrap() = true;
        let r = chat(&e, Some(&tok(500, "a")), ask(100));
        assert_eq!(r.status, 200);
        let owed: u64 = r.header("x-routstr-change-pending").unwrap().parse().unwrap();
        assert!(r.header("x-cashu").is_none());
        assert_eq!(refund(&e, &tok(500, "a")).status, 503);
        *f.0.change_down.lock().unwrap() = false;
        let back = refund(&e, &tok(500, "a"));
        assert_eq!(amount_of(back.header("x-cashu").unwrap()), owed);
        // And only once.
        let again = refund(&e, &tok(500, "a"));
        assert_eq!(again.header("x-cashu"), back.header("x-cashu"));
        assert_eq!(f.0.held.load(Ordering::SeqCst), 500 - owed);
    }

    #[test]
    fn a_mint_that_does_not_answer_leaves_the_client_whole() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        *f.0.mint_down.lock().unwrap() = true;
        let r = chat(&e, Some(&tok(500, "a")), ask(100));
        assert_eq!(r.status, 503);
        assert_eq!(f.0.infer_calls.load(Ordering::SeqCst), 0);
        // Asking for a refund swaps it now and gives all of it back: the node keeps nothing.
        *f.0.mint_down.lock().unwrap() = false;
        let back = refund(&e, &tok(500, "a"));
        assert_eq!(amount_of(back.header("x-cashu").unwrap()), 500);
        assert_eq!(f.0.held.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_token_spent_elsewhere_after_a_failed_swap_gets_no_refund() {
        // The mint didn't answer, then the client spent the same coins elsewhere and asks for a
        // refund: "the mint says spent" must not read as "the node has them".
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        *f.0.mint_down.lock().unwrap() = true;
        assert_eq!(chat(&e, Some(&tok(500, "a")), ask(100)).status, 503);
        *f.0.mint_down.lock().unwrap() = false;
        f.0.spent.lock().unwrap().insert(tok(500, "a"));
        let r = refund(&e, &tok(500, "a"));
        assert_eq!(r.status, 404);
        assert!(r.header("x-cashu").is_none());
        assert_eq!(f.0.held.load(Ordering::SeqCst), 0);
        // And it stays that way.
        assert_eq!(refund(&e, &tok(500, "a")).status, 404);
    }

    #[test]
    fn a_swap_whose_answer_was_lost_is_refunded_in_full() {
        // The mint swapped it, but the node didn't hear back: the ledger says Redeeming.
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let t = tok(500, "a");
        e.put(&token_id(&t), Payment::Redeeming { mint: MINT.into(), amount: 500 }).unwrap();
        f.redeem(&t).unwrap();
        let back = refund(&e, &t);
        assert_eq!(amount_of(back.header("x-cashu").unwrap()), 500);
    }

    #[test]
    fn a_crash_while_answering_owes_everything_back() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        let t = tok(500, "a");
        f.redeem(&t).unwrap();
        e.put(&token_id(&t), Payment::Answering { mint: MINT.into(), amount: 500 }).unwrap();
        let saved = f.0.saved.lock().unwrap().clone();
        drop(e);
        let e = Engine::new(cfg(1), f.clone(), Some(&saved)).unwrap();
        assert!(matches!(e.get(&token_id(&t)), Some(Payment::Owed { owed: 500, .. })));
        assert_eq!(amount_of(refund(&e, &t).header("x-cashu").unwrap()), 500);
    }

    #[test]
    fn the_answer_is_never_longer_than_the_model_allows() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        // 99999 asked; capped at 1000, so 1000 is what it has to cover.
        let r = chat(&e, Some(&tok(1, "a")), ask(99999));
        let need = r.value()["detail"]["amount_required_msat"].as_u64().unwrap() / 1000;
        assert_eq!(need, Price { prompt: 0.01, completion: 0.1, request: 1.0 }.cost(prompt_tokens(&ask(1000)), 1000));
    }

    #[test]
    fn refusals_take_nothing() {
        let f = F::default();
        let e = Engine::new(cfg(1), f.clone(), None).unwrap();
        assert_eq!(chat(&e, None, ask(100)).status, 401);
        assert_eq!(chat(&e, Some("garbage"), ask(100)).status, 400);
        assert_eq!(chat(&e, Some("tok:https|//other.mint:500:x"), ask(100)).value()["error"]["code"], "untrusted_mint");
        let mut s = ask(100);
        s["stream"] = true.into();
        assert_eq!(chat(&e, Some(&tok(500, "a")), s).value()["error"]["code"], "stream_unsupported");
        let mut m = ask(100);
        m["model"] = "other".into();
        assert_eq!(chat(&e, Some(&tok(500, "a")), m).status, 404);
        assert!(f.0.ours.lock().unwrap().is_empty());
    }

    #[test]
    fn models_and_info_list_what_clients_read() {
        let f = F::default();
        let e = Engine::new(cfg(1), f, None).unwrap();
        let m = e.handle(&Request { method: "GET", path: "/v1/models", headers: &[], body: b"" }).value();
        assert_eq!(m["data"][0]["id"], "qwen4");
        assert_eq!(m["data"][0]["sats_pricing"]["completion"], 0.1);
        let i = e.handle(&Request { method: "GET", path: "/v1/info", headers: &[], body: b"" }).value();
        assert_eq!(i["mints"][0], MINT);
    }

    #[test]
    fn a_bad_config_is_refused() {
        let mut c = cfg(1);
        c.models[0].slots = 0;
        assert!(Engine::new(c, F::default(), None).is_err());
        let mut c = cfg(1);
        c.models[0].price.prompt = f64::NAN;
        assert!(Engine::new(c, F::default(), None).is_err());
        let mut c = cfg(1);
        c.mints.clear();
        assert!(Engine::new(c, F::default(), None).is_err());
    }
}
