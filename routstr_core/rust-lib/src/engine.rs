//! What routstr_core does, apart from the Logos wiring: answer a chat request through a Routstr
//! node (an OpenAI-compatible proxy, RIP-01), paid per request with Cashu e-cash in the `X-Cashu`
//! header, over Tor. The node sends the change back in the same header; a lost change is asked
//! for again at `/v1/balance/refund`.
//!
//! Any node will do as long as it has the model and takes the mint the wallet pays from: it knows
//! several (a built-in list, or `nodes` in config.json), and a request goes to another one when a
//! node can't be reached or its provider fails, as long as nothing was spent on the failed try.
//!
//! What this protects: the node learns neither who asks (Tor) nor an account (each request pays
//! with fresh coins). What it does not: the node, and the provider behind it, read the prompt.
//!
//! The modules it uses (the wallet, Tor) sit behind [`Deps`], so the flow is tested with fakes
//! here and wired to the real modules in glue.rs.

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// One Routstr node: its addresses (an onion service and/or https), as it lists them on Nostr.
/// They all reach the same node, so a payment made at one is refunded at any.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NodeCfg {
    pub name: String,
    pub urls: Vec<String>,
}

fn node(name: &str, urls: &[&str]) -> NodeCfg {
    NodeCfg { name: name.into(), urls: urls.iter().map(|u| u.to_string()).collect() }
}

/// Public nodes that announced themselves on Nostr (kind 38421) and answered in December 2026.
/// Any of them may go away; the others are tried then.
pub fn builtin_nodes() -> Vec<NodeCfg> {
    vec![
        node("Cypherpunk", &["http://fm633miel2afheanqq4uxyilpw2gbwend5uyehhko7i63rvpywllryad.onion", "https://routstr.cypherpunk.today"]),
        node("Happy Ending", &["http://tvidf3iwlskciv6bnulfezss2wfdhdr4zjx2ehwjgvkvfhaviqdcrlad.onion", "https://node.happyending.mom"]),
        node("Non-KYC AI", &["http://rl2c5ppy44jdvzz3j4gvcdstpmtpsqrvmigdangh6mcbu3mkrzxu6sad.onion", "https://api.nonkycai.com"]),
        node("Privacy Maxi", &["http://52hndvslde4kvtcku5txyqan73vp7jvrxmanhctoxn5oygwzc7byauyd.onion", "https://ai.redsh1ft.com"]),
        node("thefux", &["http://zdnt2juw6htljsu25ftnbvdicgvr4s3ts4ldlx2myjcuyz4woaf4l7id.onion", "https://routstr.otrta.me"]),
        node("An OpenRouter Node", &["http://eq3asax6dkuflrf6ea7ynd3jmeccdqwz2ay7xxyzwx6t4vndxbezikid.onion", "https://llm.satsandsports.cash"]),
        node("OpenAI Models for Sat", &["http://igl4kvlcbkbjfwxwg6sb534kozdyzz3h7lh3lkr6a25kjjbguvqmltad.onion", "https://api.nostrmodels.top"]),
        node("Purple Prometheus", &["http://ywzvjaeagoeww6z6nln7e3xa2zipigkccm5o5c47v7apszk2f6cjvryd.onion", "https://routstr1.purpleprometheus.com"]),
    ]
}

/// The defaults; each can be changed in config.json.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    /// The nodes to use, before the built-in list (see `builtin`).
    pub nodes: Vec<NodeCfg>,
    /// Whether the built-in list of public nodes is used too. Unset (as in a config.json written
    /// before this setting existed): only when `nodes` is empty.
    pub builtin: Option<bool>,
    /// One more node, used first (the setting from before there were several): its address, and
    /// `alternates`, other addresses of the same node.
    pub node: String,
    pub alternates: Vec<String>,
    /// The mint the wallet pays from; only nodes that take it are used. Empty (the default): any
    /// mint a node takes, and the user picks one when allowing it in Cashu Wallet.
    pub mint: String,
    pub unit: String,
    /// The most one request may cost, in `unit`.
    pub max_per_request: u64,
    /// What the wallet grant asks for, per week.
    pub weekly_limit: u64,
    /// The answer length asked for when the app doesn't say (it bounds the prepayment).
    pub default_max_tokens: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config { nodes: vec![], builtin: None, node: String::new(), alternates: vec![], mint: String::new(), unit: "sat".into(), max_per_request: 200, weekly_limit: 1000, default_max_tokens: 1024 }
    }
}

impl Config {
    /// The nodes to use, each with its usable addresses (a node with none is left out).
    pub fn node_list(&self) -> Vec<NodeCfg> {
        let mut want = vec![];
        if !self.node.trim().is_empty() {
            want.push(NodeCfg { name: String::new(), urls: std::iter::once(self.node.clone()).chain(self.alternates.iter().cloned()).collect() });
        }
        want.extend(self.nodes.iter().cloned());
        if self.builtin.unwrap_or(self.nodes.is_empty()) {
            want.extend(builtin_nodes());
        }
        let mut out: Vec<NodeCfg> = vec![];
        for n in want {
            let mut urls: Vec<String> = vec![];
            for u in n.urls.iter().filter_map(|u| check_node(u).ok()) {
                if !urls.contains(&u) && !out.iter().any(|o| o.urls.contains(&u)) {
                    urls.push(u);
                }
            }
            if !urls.is_empty() && out.len() < MAX_NODES {
                out.push(NodeCfg { name: n.name.chars().take(64).collect(), urls: urls.into_iter().take(4).collect() });
            }
        }
        out
    }

    /// The settings AI Gateway shows for this connector (ai-connector/1 `settings`): the user's
    /// own nodes, whether the public list is used too, and the most one answer may cost.
    pub fn settings(&self) -> Value {
        let mut mine: Vec<String> = vec![];
        if !self.node.trim().is_empty() {
            mine.push(std::iter::once(self.node.as_str()).chain(self.alternates.iter().map(String::as_str)).collect::<Vec<_>>().join(" "));
        }
        mine.extend(self.nodes.iter().map(|n| n.urls.join(" ")));
        json!([
            { "key": "nodes", "label": "My nodes", "type": "lines", "value": mine.join("\n"),
              "placeholder": "http://….onion  or  https://node.example.org",
              "help": "Routstr nodes to use first, one per line: https://… or http://….onion. Another address of the same node may follow on the same line after a space." },
            { "key": "publicNodes", "label": "Also use the public nodes", "type": "bool", "value": self.builtin.unwrap_or(self.nodes.is_empty()),
              "help": format!("{} public nodes that announced themselves on Nostr. Off: only your nodes answer.", builtin_nodes().len()) },
            { "key": "maxPerRequest", "label": "Most per answer (sats)", "type": "number", "value": self.max_per_request, "min": 1, "max": MAX_PER_REQUEST,
              "help": "A node is paid up front for the longest answer it could give, and sends back the change. A model that could cost more than this per answer isn't used." },
        ])
    }

    /// This config with the settings from AI Gateway applied (only the keys given), checked.
    pub fn with_settings(&self, v: &Value) -> Result<Config, String> {
        let o = v.as_object().ok_or("settings must be an object")?;
        let mut c = self.clone();
        // Pinned to what the settings showed, so adding a node doesn't drop the public list.
        c.builtin = Some(self.builtin.unwrap_or(self.nodes.is_empty()));
        for (k, val) in o {
            match k.as_str() {
                "nodes" => {
                    let text = val.as_str().ok_or("My nodes: expected text")?;
                    if text.len() > 16_384 {
                        return Err("My nodes: too long".into());
                    }
                    let mut nodes = vec![];
                    for (n, line) in text.lines().map(str::trim).filter(|l| !l.is_empty()).enumerate() {
                        let mut urls = vec![];
                        for u in line.split_whitespace() {
                            urls.push(check_node(u).map_err(|e| format!("My nodes, line {}: {e}", n + 1))?);
                        }
                        if urls.len() > 4 {
                            return Err(format!("My nodes, line {}: at most 4 addresses per node", n + 1));
                        }
                        nodes.push(NodeCfg { name: String::new(), urls });
                    }
                    if nodes.len() > MAX_NODES {
                        return Err(format!("My nodes: at most {MAX_NODES}"));
                    }
                    // The list shown folds the older single-node setting in; saving keeps it there.
                    c.node = String::new();
                    c.alternates = vec![];
                    c.nodes = nodes;
                }
                "publicNodes" => c.builtin = Some(val.as_bool().ok_or("Also use the public nodes: expected on or off")?),
                "maxPerRequest" => {
                    let m = val.as_u64().filter(|m| (1..=MAX_PER_REQUEST).contains(m)).ok_or(format!("Most per answer: a whole number from 1 to {MAX_PER_REQUEST}"))?;
                    c.max_per_request = m;
                }
                other => return Err(format!("unknown setting {other}")),
            }
        }
        if c.node_list().is_empty() {
            return Err("No node left: add one under My nodes, or use the public nodes".into());
        }
        Ok(c)
    }
}

/// The most "Most per answer" may be set to, in sats.
pub const MAX_PER_REQUEST: u64 = 100_000;

pub const MAX_TOKENS: u64 = 8192;
pub const ROLES: [&str; 5] = ["system", "user", "assistant", "tool", "function"];
/// What the node may send back before it is parsed.
pub const MAX_INFO_BYTES: usize = 1 << 20;
pub const MAX_MODELS_BYTES: usize = 4 << 20;
pub const MAX_ANSWER_BYTES: usize = 16 << 20;
/// The node's price may move with the BTC rate between the model list and the answer.
pub const TOLERANCE: u64 = 1;
/// The most a listed price may be, in sats per token or per request.
pub const MAX_PRICE: f64 = 1_000_000.0;
/// A payment left open this long is given up (the node keeps refunds for a while, not forever).
pub const GIVE_UP_MS: u64 = 30 * 86_400_000;
pub const MAX_NODES: usize = 32;
/// How many nodes one answer may try.
pub const TRIES_PER_ANSWER: usize = 3;
/// A node's offer is fetched again after this long; one that didn't answer, after FAILED_MS.
const OFFER_MS: u64 = 1_800_000;
const FAILED_MS: u64 = 300_000;
/// The wallet shows at most this many mints to pick from.
const MAX_MINTS: usize = 16;

/// A node URL this connector may use: https to a public name, or plain http to an onion service.
/// Nodes announce themselves on Nostr, where anyone can list `http://127.0.0.1` or a cloud
/// metadata address, so a URL that points inside a network is refused.
pub fn check_node(url: &str) -> Result<String, String> {
    let url = url.trim().trim_end_matches('/');
    let (scheme, rest) = url.split_once("://").ok_or("the node must be an https or onion URL")?;
    let host_port = rest.split('/').next().unwrap_or("");
    if host_port.contains('@') {
        return Err("the node URL must not carry a user name".into());
    }
    let host = match host_port.rsplit_once(':') {
        Some((h, p)) if !h.contains(']') || h.ends_with(']') => {
            if p.parse::<u16>().is_err() {
                return Err("bad port in the node URL".into());
            }
            h
        }
        _ => host_port,
    }
    .to_ascii_lowercase();
    // "host." is the same host to a resolver: judge it without the dot; empty labels are refused.
    let host = host.strip_suffix('.').unwrap_or(&host).to_string();
    if host.split('.').any(|l| l.is_empty()) {
        return Err("bad host name in the node URL".into());
    }
    if host.is_empty() || !host.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.' || c == b'-') {
        return Err("the node must be named by a host name, not an address".into());
    }
    let onion = host.ends_with(".onion");
    match scheme {
        "http" if onion => {}
        "https" => {}
        _ => return Err("the node must be https, or plain http at an onion address".into()),
    }
    let last = host.rsplit('.').next().unwrap_or("");
    // An address in any notation (decimal, hex 0x7f, octal) is not a name. Names are resolved by
    // the Tor exit, never locally (that would tell the local network which nodes we use), so the
    // well-known names that resolve to loopback are refused by name too.
    let numeric = host.split('.').all(|l| !l.is_empty() && (l.bytes().all(|c| c.is_ascii_digit()) || (l.starts_with("0x") && l[2..].bytes().all(|c| c.is_ascii_hexdigit()))));
    let local = ["localhost", "local", "internal", "lan", "home", "arpa", "test", "invalid", "example", "localdomain", "intranet", "corp", "private"].contains(&last) || !host.contains('.');
    let to_loopback = ["nip.io", "sslip.io", "xip.io", "localtest.me", "lvh.me", "vcap.me", "lacolhost.com", "local.gd"].iter().any(|d| host == *d || host.ends_with(&format!(".{d}")));
    if numeric || local || to_loopback {
        return Err("the node must be a public host".into());
    }
    Ok(url.to_string())
}

/// A model's price as the node lists it (`sats_pricing`): sats per token, and per request.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Price {
    pub prompt: f64,
    pub completion: f64,
    pub request: f64,
}

impl Price {
    fn from(v: &Value) -> Option<Price> {
        // A price no sane node asks (over MAX_PRICE sats a token or a request) is refused.
        let f = |k: &str| v[k].as_f64().filter(|x| x.is_finite() && *x >= 0.0 && *x <= MAX_PRICE);
        Some(Price { prompt: f("prompt")?, completion: f("completion")?, request: f("request").unwrap_or(0.0) })
    }

    /// The fair cost of an answer with these counts, whole sats rounded up.
    pub fn cost(&self, prompt: u64, completion: u64) -> u64 {
        (prompt as f64 * self.prompt + completion as f64 * self.completion + self.request).ceil().max(0.0) as u64
    }
}

/// A generous guess of the prompt's tokens (a token is rarely under three characters). Everything
/// the node reads counts: text, tool calls an assistant made, and the tool definitions.
pub fn prompt_tokens(body: &Value) -> u64 {
    let chars = |v: &Value| -> u64 {
        match v {
            Value::Null => 0,
            Value::String(s) => s.chars().count() as u64,
            other => other.to_string().chars().count() as u64,
        }
    };
    let msgs = body["messages"].as_array().map_or(0, |ms| {
        ms.iter().map(|m| (chars(&m["content"]) + chars(&m["tool_calls"]) + chars(&m["function_call"]) + chars(&m["name"])).div_ceil(3) + 8).sum::<u64>()
    });
    let defs = ["tools", "functions", "tool_choice", "function_call", "response_format"].iter().map(|k| chars(&body[*k]).div_ceil(3)).sum::<u64>();
    msgs + defs + 16
}

/// What to pay up front: the most the answer can cost, with room for the node's rounding. Any
/// excess comes back as change.
pub fn prepay(p: Price, body: &Value) -> u64 {
    let worst = p.cost(prompt_tokens(body), body["max_tokens"].as_u64().unwrap_or(MAX_TOKENS));
    worst.saturating_add(worst / 10).saturating_add(1)
}

/// Tool definitions a request may carry (the AI Gateway allows 64 KB of them).
pub const MAX_TOOLS: usize = 128;
pub const MAX_TOOLS_BYTES: usize = 64 << 10;

fn bounded(v: &Value, what: &str, max_items: usize) -> Result<Value, String> {
    let a = v.as_array().ok_or(format!("{what} must be a list"))?;
    if a.len() > max_items || v.to_string().len() > MAX_TOOLS_BYTES {
        return Err(format!("{what}: at most {max_items} entries and 64 KB"));
    }
    if a.iter().any(|t| !t.is_object()) {
        return Err(format!("{what} must be objects"));
    }
    Ok(v.clone())
}

/// One message as it leaves: its role and content, and for tool use the calls an assistant made
/// or the call a tool message answers. Anything else (a user's `name`, app fields) stays home.
fn message(m: &Value) -> Result<Value, String> {
    let role = m["role"].as_str().filter(|r| ROLES.contains(r)).ok_or("messages must be system, user, assistant or tool")?;
    let mut o = serde_json::Map::new();
    o.insert("role".into(), role.into());
    let calls = m.get("tool_calls").filter(|v| !v.is_null());
    let fcall = m.get("function_call").filter(|v| !v.is_null());
    match (&m["content"], role) {
        (Value::String(_), _) => {
            o.insert("content".into(), m["content"].clone());
        }
        // an assistant that only called tools has no text
        (Value::Null, "assistant") if calls.is_some() || fcall.is_some() => {
            o.insert("content".into(), Value::Null);
        }
        _ => return Err("messages need text content".into()),
    }
    match role {
        "assistant" => {
            if let Some(c) = calls {
                let ok = c.as_array().is_some_and(|a| {
                    !a.is_empty() && a.len() <= MAX_TOOLS && a.iter().all(|t| t["id"].is_string() && t["function"]["name"].is_string() && t["function"]["arguments"].is_string())
                });
                if !ok {
                    return Err("tool_calls must be calls with an id, a function name and arguments".into());
                }
                o.insert("tool_calls".into(), Value::Array(c.as_array().unwrap().iter().map(|t| json!({ "id": t["id"], "type": "function", "function": { "name": t["function"]["name"], "arguments": t["function"]["arguments"] } })).collect()));
            }
            if let Some(f) = fcall {
                if !(f["name"].is_string() && f["arguments"].is_string()) {
                    return Err("function_call must have a name and arguments".into());
                }
                o.insert("function_call".into(), json!({ "name": f["name"], "arguments": f["arguments"] }));
            }
        }
        "tool" => {
            let id = m["tool_call_id"].as_str().filter(|s| !s.is_empty() && s.len() <= 256).ok_or("a tool message needs the tool_call_id it answers")?;
            o.insert("tool_call_id".into(), id.into());
        }
        "function" => {
            let n = m["name"].as_str().filter(|s| !s.is_empty() && s.len() <= 256).ok_or("a function message needs the function's name")?;
            o.insert("name".into(), n.into());
        }
        _ => {}
    }
    Ok(Value::Object(o))
}

/// The request as it leaves: an OpenAI chat request (text, and tool calling), without fields that
/// identify the app or the user (`user`, metadata, ...). The node reads all of it.
pub fn outgoing(input: &Value, default_max_tokens: u64) -> Result<Value, String> {
    let model = input["model"].as_str().filter(|m| !m.is_empty() && m.len() <= 128 && m.bytes().all(|c| c.is_ascii_graphic())).ok_or("model is needed")?;
    let msgs = input["messages"].as_array().filter(|a| !a.is_empty()).ok_or("messages are needed")?;
    let mut out = serde_json::Map::new();
    out.insert("model".into(), model.into());
    for (k, max) in [("temperature", 2.0), ("top_p", 1.0)] {
        match input.get(k) {
            None | Some(Value::Null) => {}
            Some(v) => match v.as_f64() {
                Some(x) if (0.0..=max).contains(&x) => {
                    out.insert(k.into(), json!(x));
                }
                _ => return Err(format!("{k} must be a number from 0 to {max}")),
            },
        }
    }
    match input.get("stop") {
        None | Some(Value::Null) => {}
        Some(Value::String(s)) if s.len() <= 256 => {
            out.insert("stop".into(), s.clone().into());
        }
        Some(Value::Array(a)) if a.len() <= 4 && a.iter().all(|s| s.as_str().is_some_and(|s| s.len() <= 256)) => {
            out.insert("stop".into(), Value::Array(a.clone()));
        }
        _ => return Err("stop must be a string or up to four strings".into()),
    }
    out.insert("messages".into(), Value::Array(msgs.iter().map(message).collect::<Result<Vec<_>, _>>()?));
    // tool calling: the definitions and how to use them go to the node as asked (an empty list is
    // no tools at all)
    for k in ["tools", "functions"] {
        if let Some(v) = input.get(k).filter(|v| !v.is_null() && v.as_array().is_none_or(|a| !a.is_empty())) {
            out.insert(k.into(), bounded(v, k, MAX_TOOLS)?);
        }
    }
    let has_tools = out.contains_key("tools") || out.contains_key("functions");
    for (k, needs) in [("tool_choice", "tools"), ("function_call", "functions")] {
        match input.get(k).filter(|v| !v.is_null()) {
            None => {}
            Some(v) if !out.contains_key(needs) => {
                // "none"/"auto" without tools says nothing; anything else names a missing tool
                if !matches!(v.as_str(), Some("none") | Some("auto")) {
                    return Err(format!("{k} needs {needs}"));
                }
            }
            Some(v @ Value::String(s)) if ["none", "auto", "required"].contains(&s.as_str()) => {
                out.insert(k.into(), v.clone());
            }
            Some(v @ Value::Object(_)) if v.to_string().len() <= 1024 => {
                out.insert(k.into(), v.clone());
            }
            _ => return Err(format!("{k} must be none, auto, required or one named tool")),
        }
    }
    if let Some(v) = input.get("parallel_tool_calls").filter(|v| !v.is_null()) {
        let b = v.as_bool().ok_or("parallel_tool_calls must be true or false")?;
        if has_tools {
            out.insert("parallel_tool_calls".into(), b.into());
        }
    }
    if let Some(v) = input.get("response_format").filter(|v| !v.is_null()) {
        if !v["type"].as_str().is_some_and(|t| ["text", "json_object", "json_schema"].contains(&t)) || v.to_string().len() > MAX_TOOLS_BYTES {
            return Err("response_format must be text, json_object or json_schema (up to 64 KB)".into());
        }
        out.insert("response_format".into(), v.clone());
    }
    let asked = match input.get("max_tokens").filter(|v| !v.is_null()).or(input.get("max_completion_tokens").filter(|v| !v.is_null())) {
        None => default_max_tokens,
        Some(v) => v.as_u64().ok_or("max_tokens must be a whole number")?,
    };
    // The node reserves for the longest answer allowed: always say how long that is.
    out.insert("max_tokens".into(), asked.clamp(1, MAX_TOKENS).into());
    out.insert("stream".into(), false.into());
    Ok(Value::Object(out))
}

/// Whether a request asks for tool calls (a node must list them for the model).
pub fn wants_tools(body: &Value) -> bool {
    body.get("tools").is_some() || body.get("functions").is_some()
}

/// Whether a request asks for json_schema output.
pub fn wants_schema(body: &Value) -> bool {
    body["response_format"]["type"] == "json_schema"
}

/// One HTTP answer.
pub struct Answer {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// The modules routstr_core works through. Each call may block (it runs on a worker).
pub trait Deps: Send + Sync {
    /// Over Tor (tor_module).
    fn http(&self, method: &str, url: &str, headers: &[(String, String)], body: &[u8], isolation: &str) -> Result<Answer, String>;
    /// cashu_wallet_module calls, each answering its JSON (jobs waited for).
    fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String>;
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct State {
    pub grant: Option<String>,
    pub requests: u64,
    pub spent: u64,
    pub overcharged: u64,
    pub last_error: Option<String>,
    /// Change the node handed back that the wallet hasn't taken in yet: token paid -> change.
    pub unsettled: BTreeMap<String, String>,
    /// For change still on its way after an answer: token paid -> (what was paid, the fair cost).
    pub owed: BTreeMap<String, (u64, u64)>,
    /// Token paid -> the node it went to (its first address), where its refund is asked for.
    pub paid_to: BTreeMap<String, String>,
}

/// What a node offers, as last fetched.
#[derive(Debug, Clone, Default)]
pub struct Offer {
    pub name: String,
    /// Normalized, for comparing.
    pub mints: Vec<String>,
    /// As the node wrote them (a mint URL's path is case-sensitive), for the wallet.
    pub mint_urls: Vec<String>,
    pub models: BTreeMap<String, (String, Price)>,
    /// Per model, what it takes besides text: (tool calls, json_schema output).
    pub caps: BTreeMap<String, (bool, bool)>,
}

/// What a listed model takes, from `supported_parameters` (OpenRouter's field, which Routstr nodes
/// pass on). A node that doesn't say is taken to pass tools on (they are part of the OpenAI chat
/// API every node speaks) but not to enforce a json_schema.
pub fn model_caps(m: &Value) -> (bool, bool) {
    match m["supported_parameters"].as_array() {
        None => (true, false),
        Some(a) => {
            let has = |k: &str| a.iter().any(|x| x.as_str() == Some(k));
            (has("tools"), has("structured_outputs") || has("response_format"))
        }
    }
}

/// What is known of one node: its offer (and when), and when it last failed, and why.
#[derive(Debug, Clone, Default)]
struct Seen {
    offer: Option<(Offer, u64)>,
    failed: Option<(u64, String)>,
}

/// Why a try at one node ended without an answer.
enum Miss {
    /// Nothing was spent there: another node may be tried.
    Next(String),
    /// Paid, or the user stopped it: the answer ends here.
    Stop(String),
}

pub struct Engine<D: Deps> {
    pub deps: D,
    pub cfg: Config,
    nodes: Vec<NodeCfg>,
    file: std::path::PathBuf,
    pub st: Mutex<State>,
    seen: Mutex<Vec<Seen>>,
    /// The grant as the wallet last showed it (read on a worker; describe() must not wait).
    pub grant_seen: Mutex<Value>,
    /// Per node, the address that last answered (tried first).
    active: Mutex<Vec<String>>,
    /// One save at a time (they share the .tmp file).
    saving: Mutex<()>,
    /// Tokens a refresh is settling right now (two refreshes may run at once).
    settling: Mutex<std::collections::BTreeSet<String>>,
    /// Owed change whose payment the wallet didn't list at the last refresh (expired on the second miss,
    /// so a payment made between the wallet's answer and the check is not mistaken for a lost one).
    owed_missing: Mutex<std::collections::BTreeSet<String>>,
}

fn norm_mint(u: &str) -> String {
    u.trim().trim_end_matches('/').to_ascii_lowercase()
}

/// A model an app can chat with: text in and out. Embeddings and image models are left out, and
/// so are `e2ee-` models (they need the node's encrypted body protocol, not supported yet).
fn chat_model(m: &Value) -> bool {
    let id = m["id"].as_str().unwrap_or("");
    let a = &m["architecture"];
    let has = |k: &str| a[k].as_array().is_none_or(|v| v.iter().any(|x| x == "text"));
    m["enabled"] != false && !id.is_empty() && !id.contains("embed") && !id.starts_with("e2ee-") && has("input_modalities") && has("output_modalities")
}

impl<D: Deps> Engine<D> {
    pub fn open(deps: D, cfg: Config, file: std::path::PathBuf) -> Result<Self, String> {
        // A file that can't be read is an error, not a fresh start: it records which node holds
        // which payment. A crash between write and rename leaves a complete .tmp: use it.
        let tmp = file.with_extension("tmp");
        let read = |f: &std::path::Path| std::fs::read(f).map(Some).or_else(|e| if e.kind() == std::io::ErrorKind::NotFound { Ok(None) } else { Err(format!("{}: {e}", f.display())) });
        let from_tmp = read(&tmp)?.and_then(|b| serde_json::from_slice::<State>(&b).ok());
        let st: State = match read(&file)?.map(|b| serde_json::from_slice::<State>(&b)) {
            Some(Ok(st)) => st,
            // A damaged file must not stop the module: keep it aside for inspection (the wallet
            // still holds every open payment), and go on from the .tmp if that one is whole.
            Some(Err(e)) => {
                let aside = file.with_extension(format!("damaged-{}", now_ms()));
                eprintln!("[routstr] {}: {e}; kept as {}", file.display(), aside.display());
                std::fs::rename(&file, &aside).map_err(|e| e.to_string())?;
                from_tmp.unwrap_or_default()
            }
            None => from_tmp.unwrap_or_default(),
        };
        // Prices are per sat; a msat grant would pay a thousand times too little.
        let mut cfg = cfg;
        if cfg.unit != "sat" {
            eprintln!("[routstr] unit {:?} isn't supported, using sat", cfg.unit);
            cfg.unit = "sat".into();
        }
        let nodes = cfg.node_list();
        let active = Mutex::new(nodes.iter().map(|n| n.urls[0].clone()).collect());
        let seen = Mutex::new(vec![Seen::default(); nodes.len()]);
        let e = Engine { deps, cfg, nodes, file, st: Mutex::new(st), seen, grant_seen: Mutex::new(Value::Null), active, saving: Mutex::new(()), settling: Mutex::new(Default::default()), owed_missing: Mutex::new(Default::default()) };
        e.save()?;
        Ok(e)
    }

    pub fn save(&self) -> Result<(), String> {
        let _one = self.saving.lock().unwrap();
        let s = self.st.lock().unwrap().clone();
        let tmp = self.file.with_extension("tmp");
        {
            use std::io::Write;
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600);
            }
            let mut f = o.open(&tmp).map_err(|e| e.to_string())?;
            f.write_all(&serde_json::to_vec(&s).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
            f.sync_all().map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, &self.file).map_err(|e| e.to_string())?;
        // the rename itself is durable only once the directory is
        if let Some(dir) = self.file.parent() {
            if let Ok(d) = std::fs::File::open(dir) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }

    fn fail(&self, what: String) {
        eprintln!("[routstr] {what}");
        self.note(|s| s.last_error = Some(what));
    }

    fn note(&self, f: impl FnOnce(&mut State)) {
        f(&mut self.st.lock().unwrap());
        let _ = self.save();
    }

    /// How a node is called in messages: its own name for itself, else ours, else its address.
    fn label(&self, i: usize) -> String {
        let own = self.seen.lock().unwrap()[i].offer.as_ref().map(|(o, _)| o.name.clone()).unwrap_or_default();
        [self.nodes[i].name.clone(), own].into_iter().find(|n| !n.is_empty()).unwrap_or_else(|| self.nodes[i].urls[0].clone())
    }

    /// A node's addresses to try, the one that last answered first.
    fn addrs(&self, i: usize) -> Vec<String> {
        let a = self.active.lock().unwrap()[i].clone();
        std::iter::once(a.clone()).chain(self.nodes[i].urls.iter().filter(|u| **u != a).cloned()).collect()
    }

    fn answered_at(&self, i: usize, url: &str) {
        let mut a = self.active.lock().unwrap();
        if a[i] != url {
            eprintln!("[routstr] {} answers at {url} now", self.nodes[i].urls[0]);
            a[i] = url.to_string();
        }
    }

    fn missed(&self, i: usize, why: &str) {
        eprintln!("[routstr] {}: {why}", self.nodes[i].urls[0]);
        self.seen.lock().unwrap()[i].failed = Some((now_ms(), why.to_string()));
    }

    /// GET from the first of the node's addresses that answers at all.
    fn get(&self, i: usize, path: &str, limit: usize) -> Result<Value, String> {
        let mut last = Err("no usable address".to_string());
        for n in self.addrs(i) {
            last = self.deps.http("GET", &format!("{n}{path}"), &[], &[], "node");
            if last.is_ok() {
                self.answered_at(i, &n);
                break;
            }
        }
        let a = last?;
        if a.status != 200 {
            return Err(format!("{path} answered {}", a.status));
        }
        if a.body.len() > limit {
            return Err(format!("{path} is too large"));
        }
        serde_json::from_slice(&a.body).map_err(|e| format!("{path}: {e}"))
    }

    /// One node's name, mints and chat models.
    fn fetch_offer(&self, i: usize) -> Result<Offer, String> {
        let info = self.get(i, "/v1/info", MAX_INFO_BYTES)?;
        let list = self.get(i, "/v1/models", MAX_MODELS_BYTES)?;
        let mut o = Offer {
            name: info["name"].as_str().unwrap_or("").chars().filter(|c| !c.is_control()).take(64).collect(),
            mints: vec![],
            mint_urls: info["mints"].as_array().map(|a| a.iter().filter_map(|m| m.as_str()).filter(|m| m.starts_with("https://") && m.len() <= 256).take(16).map(str::to_string).collect()).unwrap_or_default(),
            models: BTreeMap::new(),
            caps: BTreeMap::new(),
        };
        for m in list["data"].as_array().or(list.as_array()).into_iter().flatten().filter(|m| chat_model(m)).take(2000) {
            if let (Some(id), Some(p)) = (m["id"].as_str().filter(|i| i.len() <= 128 && i.bytes().all(|c| c.is_ascii_graphic())), Price::from(&m["sats_pricing"])) {
                let name: String = m["name"].as_str().unwrap_or(id).chars().take(96).collect();
                o.models.insert(id.to_string(), (name, p));
                o.caps.insert(id.to_string(), model_caps(m));
            }
        }
        o.mints = o.mint_urls.iter().map(|m| norm_mint(m)).collect();
        if o.mints.is_empty() {
            return Err("it names no mint it takes".into());
        }
        if o.models.is_empty() {
            return Err("it lists no chat model".into());
        }
        Ok(o)
    }

    /// Fetches the offers that are due (all at once, each over its own circuit), keeping the last
    /// one of a node that doesn't answer now. `due_only_if_none`: fetch only when nothing is known
    /// (a chat doesn't wait for a refresh it can do without).
    fn fetch_due(&self, due_only_if_none: bool) {
        let now = now_ms();
        let due: Vec<usize> = {
            let seen = self.seen.lock().unwrap();
            if due_only_if_none && seen.iter().any(|s| s.offer.is_some()) {
                return;
            }
            (0..self.nodes.len())
                .filter(|&i| {
                    let s = &seen[i];
                    let stale = s.offer.as_ref().is_none_or(|(_, at)| now.saturating_sub(*at) >= OFFER_MS);
                    let resting = s.failed.as_ref().is_some_and(|(at, _)| now.saturating_sub(*at) < FAILED_MS);
                    stale && !resting
                })
                .collect()
        };
        let got: Vec<(usize, Result<Offer, String>)> = std::thread::scope(|sc| {
            let hs: Vec<_> = due.iter().map(|&i| (i, sc.spawn(move || self.fetch_offer(i)))).collect();
            hs.into_iter().map(|(i, h)| (i, h.join().unwrap_or_else(|_| Err("internal error".into())))).collect()
        });
        for (i, r) in got {
            match r {
                Ok(o) => {
                    let mut seen = self.seen.lock().unwrap();
                    seen[i].offer = Some((o, now_ms()));
                    seen[i].failed = None;
                }
                Err(e) => self.missed(i, &e),
            }
        }
    }

    /// The nodes known to answer, with their offers, that take `mint` (normalized; empty: any) and
    /// the mint config.json names, if any.
    fn offers(&self, mint: &str) -> Vec<(usize, Offer)> {
        let want = norm_mint(&self.cfg.mint);
        self.seen
            .lock()
            .unwrap()
            .iter()
            .enumerate()
            .filter_map(|(i, s)| s.offer.as_ref().map(|(o, _)| (i, o.clone())))
            .filter(|(_, o)| (want.is_empty() || o.mints.contains(&want)) && (mint.is_empty() || o.mints.contains(&mint.to_string())))
            .collect()
    }

    /// Every mint some node takes, those most nodes take first, as a node wrote it.
    fn mint_choices(offers: &[(usize, Offer)]) -> Vec<String> {
        let mut count: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (_, o) in offers {
            for u in &o.mint_urls {
                count.entry(norm_mint(u)).or_insert((0, u.clone())).0 += 1;
            }
        }
        let mut v: Vec<(usize, String)> = count.into_values().collect();
        v.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        v.into_iter().map(|(_, u)| u).take(MAX_MINTS).collect()
    }

    /// The grant's mint, normalized (empty while unknown).
    fn grant_mint(&self) -> String {
        self.grant_seen.lock().unwrap()["mint"].as_str().map(norm_mint).unwrap_or_default()
    }

    /// Asks the wallet for the grant that pays for answers (the user approves it there).
    /// With no mint configured, it offers every mint the nodes take and the user picks one.
    pub fn ensure_grant(&self, mints: &[String]) -> Result<Value, String> {
        let mints = if self.cfg.mint.is_empty() { serde_json::to_string(mints).map_err(|e| e.to_string())? } else { self.cfg.mint.clone() };
        let r = self.deps.wallet(
            "request_grant",
            &[json!(mints), json!(self.cfg.unit), json!(self.cfg.weekly_limit), json!("week"), json!("Pays Routstr AI nodes per answer, in sats")],
        )?;
        let g = &r["grant"];
        self.note(|s| s.grant = g["id"].as_str().map(str::to_string));
        Ok(g.clone())
    }

    fn grant_state(&self) -> Result<Value, String> {
        let st = self.deps.wallet("status", &[])?;
        let id = self.st.lock().unwrap().grant.clone();
        Ok(st["grants"].as_array().and_then(|gs| gs.iter().find(|g| Some(g["id"].as_str().unwrap_or("")) == id.as_deref()).cloned()).unwrap_or(Value::Null))
    }

    /// Keeps things ready, on a worker: learns the nodes' models, asks for the grant, sees
    /// whether the user approved it, settles change left over. Returns whether all is ready.
    pub fn refresh(&self) -> bool {
        self.fetch_due(false);
        let all = self.offers("");
        if all.is_empty() {
            // copy the reasons out first: label() takes the same lock
            let failed: Vec<(usize, String)> = self.seen.lock().unwrap().iter().enumerate().filter_map(|(i, s)| s.failed.clone().map(|(_, e)| (i, e))).take(3).collect();
            let why: Vec<String> = failed.into_iter().map(|(i, e)| format!("{}: {e}", self.label(i))).collect();
            let any = self.seen.lock().unwrap().iter().any(|s| s.offer.is_some());
            self.fail(if any { format!("none of the Routstr nodes takes coins from {}", self.cfg.mint) } else { format!("no Routstr node answered yet ({})", why.join("; ")) });
            return false;
        }
        let mints = Self::mint_choices(&all);
        let mut g = if self.st.lock().unwrap().grant.is_some() { self.grant_state().unwrap_or(Value::Null) } else { Value::Null };
        // A grant no node can be paid from (another mint or unit, config.json changed), or one
        // the user ended: ask again.
        if !g.is_null() {
            let m = g["mint"].as_str().map(norm_mint).unwrap_or_default();
            let usable = g["unit"].as_str() == Some(self.cfg.unit.as_str())
                && all.iter().any(|(_, o)| o.mints.contains(&m))
                // A revoked grant is asked for again (that's how the user moves it to another mint);
                // a denial stays the user's word.
                && g["state"] != "revoked";
            if !usable {
                g = Value::Null;
            }
        }
        if g.is_null() {
            match self.ensure_grant(&mints) {
                Ok(n) => g = n,
                Err(e) => {
                    self.fail(format!("the wallet: {e}"));
                    return false;
                }
            }
        }
        *self.grant_seen.lock().unwrap() = g.clone();
        let unsettled: Vec<(String, String)> = self.st.lock().unwrap().unsettled.clone().into_iter().collect();
        for (t, c) in unsettled {
            self.once(&t, || self.collect(&t, &c));
        }
        // Payments left open by a lost answer or a restart.
        if let Ok(st) = self.deps.wallet("status", &[]) {
            let now = now_ms();
            let pending: Vec<&Value> = st["pending"].as_array().map(|a| a.iter().collect()).unwrap_or_default();
            for p in &pending {
                // No time, or one that isn't milliseconds since 2020 up to now: don't guess its age.
                let Some(at) = p["at"].as_u64().filter(|a| *a > 1_577_836_800_000 && *a <= now) else { continue };
                let age = now - at;
                if let Some(t) = p["token"].as_str().filter(|t| !self.st.lock().unwrap().unsettled.contains_key(*t)) {
                    if age > GIVE_UP_MS {
                        // The node never settled it: take back whatever the mint still has unspent.
                        if self.once(t, || self.take_back(t)).is_none() {
                            self.fail("a payment the node never settled can't be taken back yet".into());
                        }
                    } else if age > 600_000 {
                        self.once(t, || self.recover(t));
                    }
                }
            }
            // Change still owed for a payment the wallet no longer holds: it never came, so the
            // whole payment counts as spent (shown, not silently dropped).
            if st["pending"].is_array() {
                let open: std::collections::BTreeSet<&str> = pending.iter().filter_map(|p| p["token"].as_str()).collect();
                let gone: Vec<String> = {
                    let s = self.st.lock().unwrap();
                    s.owed.keys().filter(|t| !open.contains(t.as_str()) && !s.unsettled.contains_key(*t)).cloned().collect()
                };
                let mut missing = self.owed_missing.lock().unwrap();
                let before = std::mem::take(&mut *missing);
                for t in gone {
                    if self.settling.lock().unwrap().contains(&t) || !before.contains(&t) {
                        missing.insert(t);
                        continue;
                    }
                    self.fail("change for an answer never arrived; counted as spent".into());
                    self.landed(&t, 0);
                }
            }
        }
        g["state"] == "active"
    }

    pub fn chat(&self, input: &Value) -> Result<Value, String> {
        self.chat_cancellable(input, &|| false)
    }

    /// `cancelled` is asked before paying and before sending: a request stopped in time costs
    /// nothing (the coins come back). Once sent, the node is paid; only the change returns.
    pub fn chat_cancellable(&self, input: &Value, cancelled: &dyn Fn() -> bool) -> Result<Value, String> {
        let body = outgoing(input, self.cfg.default_max_tokens)?;
        let model = body["model"].as_str().ok_or("model is needed")?.to_string();
        let grant = self.st.lock().unwrap().grant.clone().ok_or("set up the wallet grant first (Cashu Wallet → Apps)")?;
        self.fetch_due(true);
        // Right after a start the grant's mint isn't known until the wallet answers: ask now, so
        // only nodes that take coins from it are tried (a node handed coins from a mint it doesn't
        // take answers "mint unreachable").
        if self.grant_mint().is_empty() {
            if let Ok(n) = self.grant_state() {
                *self.grant_seen.lock().unwrap() = n;
            }
        }
        let mint = self.grant_mint();
        let (tools, schema) = (wants_tools(&body), wants_schema(&body));
        let with_model: Vec<(usize, Offer)> = self.offers("").into_iter().filter(|(_, o)| o.models.contains_key(&model)).collect();
        if with_model.is_empty() {
            return Err(if self.offers("").is_empty() { "no Routstr node has answered yet; try again in a minute".to_string() } else { format!("no Routstr node offers {model} now; pick another model") });
        }
        // Only nodes whose model takes what is asked (tool calls, a json_schema).
        let can = |o: &Offer| o.caps.get(&model).copied().unwrap_or((true, false));
        let with_model: Vec<(usize, Offer)> = with_model.into_iter().filter(|(_, o)| (!tools || can(o).0) && (!schema || can(o).1)).collect();
        if with_model.is_empty() {
            return Err(format!("no Routstr node offers {model} with {} now; pick another model", if tools { "tool calls" } else { "json_schema output" }));
        }
        // Cheapest first; a node that failed in the last minutes after the others.
        let now = now_ms();
        let mut cands: Vec<(bool, u64, usize, Price)> = with_model
            .iter()
            .filter(|(_, o)| mint.is_empty() || o.mints.contains(&mint))
            .map(|(i, o)| {
                let p = o.models[&model].1;
                let failed = self.seen.lock().unwrap()[*i].failed.as_ref().is_some_and(|(at, _)| now.saturating_sub(*at) < FAILED_MS);
                (failed, prepay(p, &body), *i, p)
            })
            .collect();
        if cands.is_empty() {
            let names: Vec<String> = with_model.iter().map(|(i, _)| self.label(*i)).take(4).collect();
            return Err(format!("the nodes that offer {model} ({}) don't take coins from your mint; pick another model, or move sats to a mint they take", names.join(", ")));
        }
        cands.sort_by_key(|c| (c.0, c.1, c.2));
        if cands.iter().all(|c| c.1 > self.cfg.max_per_request) {
            return Err(format!("this could cost {} {}; the limit per request is {}", cands[0].1, self.cfg.unit, self.cfg.max_per_request));
        }
        let bytes = serde_json::to_vec(&body).map_err(|e| e.to_string())?;
        let mut misses = vec![];
        for (_, need, i, price) in cands.into_iter().filter(|c| c.1 <= self.cfg.max_per_request).take(TRIES_PER_ANSWER) {
            match self.chat_at(i, &bytes, price, need, &grant, cancelled) {
                Ok(v) => return Ok(v),
                Err(Miss::Stop(e)) => return Err(e),
                Err(Miss::Next(e)) => {
                    self.missed(i, &e);
                    misses.push(format!("{}: {e}", self.label(i)));
                }
            }
        }
        let e = format!("no Routstr node could answer with {model} right now; nothing was spent (tried {})", misses.join("; "));
        self.fail(e.clone());
        Err(e)
    }

    /// One try at node `i`.
    #[allow(clippy::too_many_arguments)]
    fn chat_at(&self, i: usize, bytes: &[u8], price: Price, mut need: u64, grant: &str, cancelled: &dyn Fn() -> bool) -> Result<Value, Miss> {
        let stop = |e: &str| Miss::Stop(e.to_string());
        // Reach the node before paying, on the circuit the request will use: a fresh onion circuit
        // sometimes fails to build, and failing here costs nothing.
        let iso = {
            let mut b = [0u8; 8];
            getrandom::fill(&mut b).map_err(|e| stop(&e.to_string()))?;
            format!("chat-{}", hex::encode(b))
        };
        // Each of the node's addresses twice; the request then goes where the node answered.
        let mut reached = Err(String::new());
        let mut node = String::new();
        'tries: for n in self.addrs(i) {
            for _ in 0..2 {
                if cancelled() {
                    return Err(stop("cancelled"));
                }
                reached = self.deps.http("GET", &format!("{n}/v1/info"), &[], &[], &iso).and_then(|a| if a.status == 200 { Ok(()) } else { Err(format!("HTTP {}", a.status)) });
                if reached.is_ok() {
                    node = n.clone();
                    break 'tries;
                }
            }
        }
        reached.map_err(|e| Miss::Next(format!("can't be reached over Tor ({e})")))?;
        self.answered_at(i, &node);
        // Once more if the node asks for a larger prepayment than guessed (it says how much).
        for attempt in 0..2 {
            if need > self.cfg.max_per_request {
                return Err(Miss::Next(format!("it asks for {need} {}, over the limit per request", self.cfg.unit)));
            }
            if cancelled() {
                return Err(stop("cancelled"));
            }
            let paid = self.deps.wallet("spend", &[json!(grant), json!(need)]).inspect_err(|e| self.fail(format!("the wallet: {e}"))).map_err(|e| stop(&e))?;
            let token = paid["token"].as_str().ok_or_else(|| stop("the wallet gave no token"))?.to_string();
            let value = paid["amount"].as_u64().unwrap_or(need);
            self.note(|s| {
                s.paid_to.insert(token.clone(), self.nodes[i].urls[0].clone());
            });
            // The wallet's coins may add up to more than asked; never hand a node more than the
            // limit per request.
            if value > self.cfg.max_per_request {
                self.take_back(&token);
                return Err(stop(&format!("the wallet could only pay with {value} {} at once, over the limit per request ({}); try again after a top-up or a move", self.cfg.unit, self.cfg.max_per_request)));
            }
            if cancelled() {
                let _ = self.deps.wallet("reclaim", &[json!(token)]);
                self.note(|s| {
                    s.paid_to.remove(&token);
                });
                return Err(stop("cancelled"));
            }
            let headers = vec![("content-type".to_string(), "application/json".to_string()), ("x-cashu".to_string(), token.clone())];
            let answer = match self.deps.http("POST", &format!("{node}/v1/chat/completions"), &headers, bytes, &iso) {
                Ok(a) if a.body.len() > MAX_ANSWER_BYTES => {
                    self.recover(&token);
                    return Err(stop("the node's answer is too large"));
                }
                Ok(a) => a,
                Err(e) => {
                    let back = self.recover(&token);
                    self.note(|s| s.spent += back.map_or(0, |b| value.saturating_sub(b)));
                    // All of it back: the node never took the request, another may.
                    if back == Some(value) {
                        return Err(Miss::Next(format!("the request was lost ({e})")));
                    }
                    return Err(stop(&format!("the node {}: {e}", self.label(i))));
                }
            };
            let v = answer.json();
            let detail = if v["detail"].is_object() { &v["detail"] } else { &v };
            // Not enough: the node refused before taking the coins. Take them back, pay what it asked.
            if answer.status == 402 && answer.header("x-cashu").is_none() && attempt == 0 {
                if let Some(msat) = detail["amount_required_msat"].as_u64().or(detail["error"]["details"]["required_msats"].as_u64()) {
                    // Only when every coin came back: a node that kept some (or all) of the first
                    // payment and still asks for more is not paid again.
                    match self.recover(&token) {
                        Some(back) if back == value => {
                            need = msat.div_ceil(1000).saturating_add(1);
                            continue;
                        }
                        Some(back) => {
                            self.note(|s| s.spent += value.saturating_sub(back));
                            return Err(stop(&format!("the node {} kept {} {} and asked for more; not paying again", self.label(i), value.saturating_sub(back), self.cfg.unit)));
                        }
                        None => return Err(stop(&format!("the node {} asked for more; your payment is being returned", self.label(i)))),
                    }
                }
            }
            // Settle the payment before anything else can fail. The change: in the X-Cashu header,
            // or, when the node's own provider failed, as a full refund in the error body
            // (routstr-core: error.refund_token); else ask the node for it, or take the coins back.
            let refund = v["error"]["refund_token"].as_str().or(detail["error"]["refund_token"].as_str()).filter(|c| c.starts_with("cashu")).map(str::to_string);
            let back = match answer.header("x-cashu").filter(|c| !c.trim().is_empty()).map(str::to_string).or(refund) {
                Some(c) => self.collect(&token, &c),
                None => self.recover(&token),
            };
            let pending = back.is_none();
            let cost = value.saturating_sub(back.unwrap_or(0));
            if answer.status != 200 {
                let msg = detail["error"]["message"].as_str().or(detail["error"].as_str()).or(detail["message"].as_str()).or(v["detail"].as_str()).map(|m| m.chars().filter(|c| !c.is_control()).take(300).collect::<String>()).unwrap_or_else(|| format!("HTTP {}", answer.status));
                if !pending {
                    self.note(|s| s.spent += cost);
                }
                let up = v["error"]["upstream_status"].as_u64().or(detail["error"]["upstream_status"].as_u64());
                let what = if v["error"]["type"] == "upstream_error" || up.is_some() {
                    format!("its provider couldn't answer{}", up.map(|c| format!(" (HTTP {c})")).unwrap_or_default())
                } else {
                    format!("{msg} (HTTP {})", answer.status)
                };
                // The payment came back whole: another node may be tried at no cost.
                if !pending && cost == 0 {
                    return Err(Miss::Next(what));
                }
                let back_note = if pending { "your payment is being returned" } else { "the rest of your payment came back" };
                return Err(stop(&format!("the Routstr node {}: {what} ({back_note})", self.label(i))));
            }
            if !v["choices"].is_array() {
                if !pending {
                    self.note(|s| s.spent += cost);
                }
                return Err(stop("the node's answer is not a chat completion"));
            }
            let u = &v["usage"];
            let fair = price.cost(u["prompt_tokens"].as_u64().unwrap_or(0), u["completion_tokens"].as_u64().unwrap_or(0));
            // The counts are the node's own word; a node that inflates them isn't caught here.
            let over = if pending { 0 } else { cost.saturating_sub(fair.saturating_add(TOLERANCE)) };
            self.note(|s| {
                s.requests += 1;
                if pending {
                    s.owed.insert(token.clone(), (value, fair));
                } else {
                    s.spent += cost;
                    s.last_error = None;
                }
                s.overcharged += over;
            });
            self.seen.lock().unwrap()[i].failed = None;
            if let Ok(n) = self.grant_state() {
                *self.grant_seen.lock().unwrap() = n;
            }
            let mut resp = v.clone();
            if let Some(o) = resp.as_object_mut() {
                // Ids the node made up for its own records: not the app's business.
                o.remove("id");
                o.remove("system_fingerprint");
            }
            return Ok(json!({ "response": resp, "cost": cost, "fair": fair, "overcharged": over, "changePending": pending, "node": self.label(i) }));
        }
        Err(Miss::Next("it wants more than it said".into()))
    }

    /// Takes change into the wallet, keeping it on disk first: a failed settle is retried by
    /// `refresh`, never lost. `Some(amount back)` once the wallet has it.
    pub fn collect(&self, token: &str, change: &str) -> Option<u64> {
        self.collect_from(token, change, false)
    }

    /// `asked`: this change already came from the refund endpoint (don't ask the node again).
    fn collect_from(&self, token: &str, change: &str, asked: bool) -> Option<u64> {
        self.note(|s| {
            s.unsettled.insert(token.to_string(), change.to_string());
        });
        match self.deps.wallet("settle", &[json!(token), json!(change)]) {
            // Change whose coins were spent elsewhere (the node handed out change it had already
            // given away): the wallet has closed the payment, so no later refund could be taken in.
            // It is counted as spent, and the node as having overcharged.
            Ok(v) if v["alreadySpent"] == true => {
                self.fail("the node's change had already been spent; the payment is counted as spent".into());
                self.landed(token, 0);
                Some(0)
            }
            Ok(v) => {
                let back = v["amount"].as_u64().unwrap_or(0);
                self.landed(token, back);
                Some(back)
            }
            Err(e) if e.contains("no such pending token") => {
                self.landed(token, 0);
                Some(0)
            }
            // Change we can't use is not the end of the payment: the node still owes it. Ask the
            // node that was paid for the refund, then let the mint decide; keep paid_to until then.
            Err(e) if e.contains("not a Cashu token") || e.contains("another mint") || e.contains("already spent") || e.contains("not your token") => {
                self.fail(format!("the node's change is unusable: {e}"));
                self.note(|s| {
                    s.unsettled.remove(token);
                });
                if asked {
                    self.take_back(token)
                } else {
                    self.recover(token)
                }
            }
            Err(e) => {
                self.fail(format!("change not collected yet: {e}"));
                None
            }
        }
    }

    fn landed(&self, token: &str, back: u64) {
        self.note(|s| {
            s.unsettled.remove(token);
            s.paid_to.remove(token);
            if let Some((value, fair)) = s.owed.remove(token) {
                let cost = value.saturating_sub(back);
                s.spent += cost;
                s.overcharged += cost.saturating_sub(fair.saturating_add(TOLERANCE));
            }
        });
    }

    /// Where to ask for a payment's refund: the addresses of the node it went to. A payment from
    /// before nodes were recorded went to the first node.
    fn refund_addrs(&self, token: &str) -> Vec<String> {
        let to = self.st.lock().unwrap().paid_to.get(token).cloned();
        match to {
            Some(key) => match self.nodes.iter().position(|n| n.urls[0] == key) {
                Some(i) => self.addrs(i),
                None => check_node(&key).map(|u| vec![u]).unwrap_or_default(),
            },
            None if !self.nodes.is_empty() => self.addrs(0),
            None => vec![],
        }
    }

    /// After a lost answer, or none with the answer: the node keeps the change for the payment
    /// (RIP-01 refund by the paying token); a node that never saw it gives the coins back to us.
    /// `Some(amount back)` when done, `None` when still to retry.
    pub fn recover(&self, token: &str) -> Option<u64> {
        // any address of the node will do: it is the same node, holding the same refunds
        let mut got = Err("the node has no usable address".to_string());
        for n in self.refund_addrs(token) {
            got = self.deps.http("POST", &format!("{n}/v1/balance/refund"), &[("x-cashu".into(), token.into())], &[], "recover");
            if got.is_ok() {
                break;
            }
        }
        if let Ok(a) = &got {
            if a.body.len() <= MAX_INFO_BYTES {
                let v = a.json();
                let kind = v["detail"]["error"]["type"].as_str().unwrap_or("");
                match a.status {
                    200 => {
                        let c = a.header("x-cashu").or(v["token"].as_str()).filter(|c| !c.trim().is_empty()).map(str::to_string);
                        // No change in the answer: the node's word alone doesn't write the token off;
                        // the mint decides (an unspent token comes back, a spent one is closed).
                        return match c {
                            Some(c) => self.collect_from(token, &c, true),
                            None => self.take_back(token),
                        };
                    }
                    // Charged in full, or the node lost the change: whatever the mint still has
                    // unspent comes back.
                    409 => {
                        if kind != "token_already_spent" {
                            self.fail(format!("the node lost the change: {}", v["detail"]["error"]["message"].as_str().unwrap_or("refund failed")));
                        }
                        return self.take_back(token);
                    }
                    // Being settled at the node: ask again later.
                    425 => return None,
                    // The node never saw this payment: the coins are ours to take back.
                    404 => return self.take_back(token),
                    _ => {}
                }
            }
        }
        // The node couldn't be asked, or answered something else: ask again later. Taking the
        // coins back now would close the payment if the node already redeemed them, and the
        // node keeps the change for months.
        if let Err(e) = got {
            self.fail(format!("the refund can't be asked for yet: {e}"));
        }
        None
    }

    /// Runs `f` unless another refresh is already settling this token.
    fn once(&self, token: &str, f: impl FnOnce() -> Option<u64>) -> Option<u64> {
        if !self.settling.lock().unwrap().insert(token.to_string()) {
            return None;
        }
        let r = f();
        self.settling.lock().unwrap().remove(token);
        r
    }

    /// Asks the wallet to swap the paying token back. The mint decides: unspent coins return,
    /// spent ones close the payment with nothing back. `None` while the mint can't be asked.
    fn take_back(&self, token: &str) -> Option<u64> {
        match self.deps.wallet("reclaim", &[json!(token)]) {
            Ok(v) => {
                let back = v["amount"].as_u64().unwrap_or(0);
                self.landed(token, back);
                Some(back)
            }
            Err(e) if e.contains("no such pending token") => {
                self.landed(token, 0);
                Some(0)
            }
            Err(e) => {
                self.fail(format!("coins not recovered yet: {e}"));
                None
            }
        }
    }

    /// For AI Gateway's connector list.
    pub fn describe(&self) -> Value {
        let s = self.st.lock().unwrap().clone();
        let grant = self.grant_seen.lock().unwrap().clone();
        let mint = self.grant_mint();
        let all = self.offers("");
        let usable = self.offers(&mint);
        let names: Vec<String> = usable.iter().map(|(i, _)| self.label(*i)).collect();
        let ready = grant["state"] == "active" && !usable.is_empty();
        let mut setup = vec![];
        if grant["state"] != "active" {
            setup.push(json!({ "label": "Allow it to pay", "help": if grant["state"] == "pending" { "Open Cashu Wallet → Apps, pick a mint where you have sats, and allow routstr_core (up to the weekly limit)." } else { "Install the Cashu Wallet app, then allow routstr_core there (Cashu Wallet → Apps)." } }));
        }
        let short = s.last_error.as_deref().is_some_and(|e| e.contains("top up") || e.contains("over the limit"));
        if grant["state"] == "active" && (s.requests == 0 || short) {
            let m = grant["mint"].as_str().unwrap_or("").to_string();
            setup.push(json!({ "label": "Fund it", "value": m, "help": format!("It pays from this mint (the one you picked in Cashu Wallet). Top up there: Top up → this mint, unit {}, bolt11, pay the Lightning invoice, Check. A short answer costs about a sat. To pay from another mint, revoke routstr_core in Cashu Wallet → Apps; it asks again and you pick.", self.cfg.unit) }));
        }
        if all.is_empty() {
            setup.push(json!({ "label": "Reach the nodes", "value": format!("{} nodes", self.nodes.len()), "help": "Waiting for the Routstr nodes to answer over Tor (the first time can take a minute)." }));
        } else if grant["state"] == "active" && usable.is_empty() {
            setup.push(json!({ "label": "Pick another mint", "value": grant["mint"], "help": "None of the Routstr nodes that answer now takes coins from this mint. Revoke routstr_core in Cashu Wallet → Apps and pick another mint when it asks again, or wait for the nodes to come back." }));
        }
        let name = match names.as_slice() {
            [] => "Routstr".to_string(),
            [one] if !one.is_empty() => format!("Routstr ({one})"),
            many => format!("Routstr ({} nodes)", many.len()),
        };
        json!({
            "protocol": "ai-connector/1",
            "name": name,
            "privacy": "standard",
            "ready": ready,
            "setup": setup,
            "note": "Paid per answer with Cashu e-cash, over Tor: the Routstr node and the provider behind it read the prompt, but don't learn who sent it. Any node that has the model and takes your mint answers; another is tried when one fails.",
            "settings": self.cfg.settings(),
            "stats": { "requests": s.requests, "spent": s.spent, "overcharged": s.overcharged, "unit": self.cfg.unit, "left": grant["left"], "lastError": s.last_error, "node": names.join(", "), "nodes": names.len(), "known": self.nodes.len() },
        })
    }

    /// From what the last refresh learnt (no network: this answers on the dispatching thread):
    /// every model a node that takes the grant's mint offers, at the lowest price listed.
    pub fn models(&self) -> Result<Value, String> {
        let offers = self.offers(&self.grant_mint());
        if offers.is_empty() {
            return Err(if self.offers("").is_empty() { "no Routstr node has answered yet".into() } else { "no Routstr node that answers takes coins from your mint".into() });
        }
        // Per model: the nodes offering it, cheapest first (where an answer goes first).
        let mut by: BTreeMap<String, Vec<(f64, String, Price, String)>> = BTreeMap::new();
        let mut caps: BTreeMap<String, (bool, bool)> = BTreeMap::new();
        for (i, o) in &offers {
            let label = self.label(*i);
            for (id, (name, p)) in &o.models {
                by.entry(id.clone()).or_default().push((p.prompt + p.completion, name.clone(), *p, label.clone()));
                // a model takes tools (a json_schema) when any node offering it does: the answer goes there
                let c = o.caps.get(id).copied().unwrap_or((true, false));
                let e = caps.entry(id.clone()).or_insert((false, false));
                *e = (e.0 || c.0, e.1 || c.1);
            }
        }
        let round = |x: f64| (x * 1e6 * 100.0).round() / 100.0;
        Ok(Value::Array(
            by.into_iter()
                .map(|(id, mut v)| {
                    v.sort_by(|a, b| a.0.total_cmp(&b.0));
                    let (_, name, p, _) = v[0].clone();
                    let via: Vec<String> = v.into_iter().map(|x| x.3).collect();
                    let (tools, schema) = caps.get(&id).copied().unwrap_or((true, false));
                    json!({ "id": id, "name": name, "privacy": "standard", "tools": tools, "jsonSchema": schema, "price": { "in": round(p.prompt), "out": round(p.completion), "per": 1_000_000, "request": p.request }, "unit": self.cfg.unit, "via": via })
                })
                .collect(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as M;

    #[test]
    fn node_urls() {
        assert!(check_node("https://routstr.example.org").is_ok());
        assert!(check_node("http://abc.onion").is_ok());
        assert!(check_node("https://node.example.net:8443/").is_ok());
        for bad in ["http://routstr.example.org", "http://127.0.0.1:8000", "https://127.0.0.1", "https://localhost", "http://169.254.169.254.nip.io", "https://redis:6398", "http://kubernetes.default.svc:443", "https://[::1]", "https://a@b.com", "ftp://x.onion", "https://svc.internal", "https://localtest.me", "https://a.lvh.me", "https://0x7f.0.0.1", "https://vcap.me:443"] {
            assert!(check_node(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn requests_leave_trimmed() {
        let o = outgoing(&json!({ "model": "m", "messages": [{ "role": "user", "content": "hi", "name": "x" }], "user": "me", "metadata": {"a":1}, "stream": true, "seed": 3 }), 1024).unwrap();
        assert_eq!(o["messages"][0], json!({ "role": "user", "content": "hi" }));
        assert!(o.get("user").is_none() && o.get("metadata").is_none() && o.get("seed").is_none());
        assert_eq!(o["stream"], false);
        assert_eq!(o["max_tokens"], 1024);
        assert_eq!(outgoing(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "max_tokens": 99999 }), 1024).unwrap()["max_tokens"], 8192);
        assert_eq!(outgoing(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "stop": ["a", "b"] }), 1024).unwrap()["stop"], json!(["a", "b"]));
        assert!(outgoing(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "tools": [1] }), 1024).is_err());
        assert!(outgoing(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "tools": {} }), 1024).is_err());
        assert!(outgoing(&json!({ "model": "m", "messages": [{ "role": "user", "content": "x" }], "temperature": 3 }), 1024).is_err());
        assert!(outgoing(&json!({ "model": "m", "messages": [{ "role": "tool", "content": "x" }] }), 1024).is_err());
    }

    #[test]
    fn prices() {
        let p = Price { prompt: 0.0001, completion: 0.0007, request: 0.001 };
        assert_eq!(p.cost(0, 0), 1);
        assert_eq!(p.cost(1000, 1000), 1);
        assert_eq!(p.cost(10_000, 10_000), 9);
        let b = json!({ "messages": [{ "content": "x".repeat(300) }], "max_tokens": 1024 });
        assert!(prepay(p, &b) >= p.cost(100, 1024));
    }

    const MODELS: &str = r#"{"data":[
        {"id":"m","name":"Model M","architecture":{"input_modalities":["text"],"output_modalities":["text"]},"sats_pricing":{"prompt":0.001,"completion":0.002,"request":0.001}},
        {"id":"text-embedding-x","sats_pricing":{"prompt":0.001,"completion":0}},
        {"id":"e2ee-y","sats_pricing":{"prompt":0.001,"completion":0.001}},
        {"id":"img","architecture":{"output_modalities":["image"]},"sats_pricing":{"prompt":0.001,"completion":0.001}},
        {"id":"off","enabled":false,"sats_pricing":{"prompt":0.001,"completion":0.001}}]}"#;

    /// A node and a wallet in memory, to walk the flow and its failure paths.
    struct Fake {
        log: M<Vec<String>>,
        change: Option<String>,
        status: u16,
        lose_answer: bool,
        usage: (u64, u64),
        /// What /v1/balance/refund answers: (status, change token).
        refund: (u16, Option<String>),
        settle_fails: M<bool>,
        /// Answer 402 asking for this many msat to the first payment.
        want_msat: Option<u64>,
        mints: &'static str,
        /// What the mint gives back on a reclaim: None = the whole token (the node never spent it).
        kept_back: Option<u64>,
        /// The node can't be reached at all / only its refund endpoint can't.
        down: bool,
        refund_down: bool,
    }

    fn fake() -> Fake {
        Fake { log: M::new(vec![]), change: Some("CHANGE".into()), status: 200, lose_answer: false, usage: (10, 20), refund: (404, None), settle_fails: M::new(false), want_msat: None, mints: r#"["https://mint.minibits.cash/Bitcoin"]"#, kept_back: None, down: false, refund_down: false }
    }

    impl Deps for Fake {
        fn http(&self, method: &str, url: &str, headers: &[(String, String)], sent: &[u8], _iso: &str) -> Result<Answer, String> {
            let paid = headers.iter().find(|(k, _)| k == "x-cashu").map(|(_, v)| v.clone()).unwrap_or_default();
            self.log.lock().unwrap().push(format!("{method} {url} {paid}"));
            if self.down || (self.refund_down && url.ends_with("/v1/balance/refund")) {
                return Err("circuit failed".into());
            }
            if url.ends_with("/v1/info") {
                return Ok(Answer { status: 200, headers: vec![], body: format!(r#"{{"name":"Test node","mints":{}}}"#, self.mints).into_bytes() });
            }
            if url.ends_with("/v1/models") {
                return Ok(Answer { status: 200, headers: vec![], body: MODELS.as_bytes().to_vec() });
            }
            if url.ends_with("/v1/balance/refund") {
                let (st, c) = &self.refund;
                let body = match st {
                    200 => json!({ "token": c, "sats": "3" }),
                    409 => json!({ "detail": { "error": { "type": "token_already_spent", "message": "charged in full" } } }),
                    _ => json!({ "detail": "Refund not found" }),
                };
                return Ok(Answer { status: *st, headers: vec![], body: body.to_string().into_bytes() });
            }
            assert!(paid.starts_with("TOKEN"), "{paid}");
            if let Some(msat) = self.want_msat.filter(|_| paid == "TOKEN1") {
                return Ok(Answer { status: 402, headers: vec![], body: json!({ "detail": { "amount_required_msat": msat, "type": "minimum_balance_required" } }).to_string().into_bytes() });
            }
            if self.lose_answer {
                return Err("connection lost".into());
            }
            let mut h = vec![];
            if let Some(c) = &self.change {
                h.push(("x-cashu".to_string(), c.clone()));
            }
            let tools = serde_json::from_slice::<Value>(sent).ok().is_some_and(|b| b.get("tools").is_some());
            let body = if self.status == 200 && tools {
                json!({ "id": "gen-1", "choices": [{ "finish_reason": "tool_calls", "message": { "role": "assistant", "content": null, "tool_calls": [{ "id": "call_1", "type": "function", "function": { "name": "weather", "arguments": "{\"city\":\"Brno\"}" } }] } }], "usage": { "prompt_tokens": self.usage.0, "completion_tokens": self.usage.1 } })
            } else if self.status == 200 { json!({ "id": "gen-1", "choices": [{ "message": { "role": "assistant", "content": "Paris" } }], "usage": { "prompt_tokens": self.usage.0, "completion_tokens": self.usage.1 } }) } else { json!({ "detail": { "error": { "message": "upstream down" } } }) };
            Ok(Answer { status: self.status, headers: h, body: body.to_string().into_bytes() })
        }
        fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
            let mut log = self.log.lock().unwrap();
            log.push(format!("wallet {method} {}", args.get(1).map(|a| a.to_string()).unwrap_or_default()));
            let n = log.iter().filter(|l| l.starts_with("wallet spend")).count();
            match method {
                "spend" => Ok(json!({ "token": format!("TOKEN{n}"), "amount": args[1].as_u64().unwrap() + 1 })),
                "settle" if *self.settle_fails.lock().unwrap() => Err("the mint is unreachable".into()),
                "settle" if args[1] == "" => Ok(json!({ "amount": 0 })),
                "settle" if args[1] == "GARBAGE" => Err("change is not a Cashu token: bad prefix".into()),
                "settle" if args[1] == "SPENT" => Ok(json!({ "state": "done", "amount": 0, "alreadySpent": true })),
                "settle" if args[1] == "BUSY" => Err("busy: too many wallet requests at once".into()),
                "settle" => Ok(json!({ "amount": 3 })),
                "reclaim" => {
                    // TOKENn is the n-th spend, worth what was asked + 1
                    let k: usize = args[0].as_str().unwrap_or("").trim_start_matches("TOKEN").parse().unwrap_or(0);
                    let spends: Vec<u64> = log.iter().filter_map(|l| l.strip_prefix("wallet spend ")).filter_map(|a| a.parse().ok()).collect();
                    let value = spends.get(k.wrapping_sub(1)).map_or(5, |a| a + 1);
                    Ok(json!({ "amount": self.kept_back.unwrap_or(value) }))
                }
                _ => Err(format!("unexpected {method}")),
            }
        }
    }

    fn one(urls: &[&str]) -> Config {
        Config { nodes: vec![node("", urls)], ..Config::default() }
    }

    fn engine(f: Fake) -> (Engine<Fake>, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        let e = Engine::open(f, one(&["http://n.onion"]), d.path().join("s.json")).unwrap();
        e.st.lock().unwrap().grant = Some("G".into());
        (e, d)
    }

    fn req() -> Value {
        json!({ "model": "m", "messages": [{ "role": "user", "content": "capital of France?" }], "max_tokens": 100 })
    }

    fn log(e: &Engine<Fake>) -> Vec<String> {
        e.deps.log.lock().unwrap().clone()
    }

    #[test]
    fn the_offer_keeps_chat_models_only() {
        let (e, _d) = engine(fake());
        e.fetch_due(false);
        let o = e.offers("")[0].1.clone();
        assert_eq!(o.models.keys().collect::<Vec<_>>(), vec!["m"]);
        assert_eq!(o.name, "Test node");
        let ms = e.models().unwrap();
        assert_eq!(ms[0]["price"]["in"], 1000.0);
        assert_eq!(ms[0]["privacy"], "standard");
    }

    #[test]
    fn a_node_that_refuses_our_mint_is_not_used() {
        // Only when config.json names a mint: by default any mint the node takes will do.
        let (mut e, _d) = engine(Fake { mints: r#"["https://other.mint"]"#, ..fake() });
        e.cfg.mint = "https://mint.minibits.cash/Bitcoin".into();
        assert!(!e.refresh());
        assert!(e.st.lock().unwrap().last_error.as_deref().unwrap_or("").contains("takes coins from"));
        assert!(e.chat(&req()).is_err());
        assert!(!log(&e).iter().any(|l| l.starts_with("wallet spend")));
    }

    #[test]
    fn a_paid_answer_with_change() {
        let (e, _d) = engine(fake());
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["response"]["choices"][0]["message"]["content"], "Paris");
        assert!(r["response"].get("id").is_none());
        let need = prepay(Price { prompt: 0.001, completion: 0.002, request: 0.001 }, &outgoing(&req(), 1024).unwrap());
        assert_eq!(r["cost"], need + 1 - 3);
        assert_eq!(r["fair"], 1);
        assert!(log(&e).iter().any(|l| l.starts_with("wallet settle")));
        assert_eq!(e.st.lock().unwrap().requests, 1);
    }

    #[test]
    fn a_larger_prepayment_is_paid_once_asked() {
        let (e, _d) = engine(Fake { want_msat: Some(7_500), ..fake() });
        let r = e.chat(&req()).unwrap();
        let l = log(&e);
        assert!(l.iter().any(|x| x.starts_with("wallet reclaim")), "{l:?}");
        assert!(l.contains(&"wallet spend 9".to_string()), "{l:?}");
        assert_eq!(r["response"]["choices"][0]["message"]["content"], "Paris");
    }

    #[test]
    fn a_lost_answer_asks_for_the_refund() {
        let (e, _d) = engine(Fake { lose_answer: true, refund: (200, Some("LATE".into())), ..fake() });
        assert!(e.chat(&req()).is_err());
        let l = log(&e);
        assert!(l.iter().any(|x| x.contains("/v1/balance/refund TOKEN1")), "{l:?}");
        assert!(l.iter().any(|x| x.starts_with("wallet settle")), "{l:?}");
        assert!(!l.iter().any(|x| x.starts_with("wallet reclaim")), "{l:?}");
    }

    #[test]
    fn an_unseen_payment_takes_the_coins_back() {
        let (e, _d) = engine(Fake { lose_answer: true, ..fake() });
        assert!(e.chat(&req()).is_err());
        assert!(log(&e).iter().any(|x| x.starts_with("wallet reclaim")));
    }

    #[test]
    fn charged_in_full_settles_with_nothing_back() {
        // the node says it took everything, and the mint agrees (nothing unspent comes back)
        let (e, _d) = engine(Fake { change: None, refund: (409, None), kept_back: Some(0), ..fake() });
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["changePending"], false);
        let l = log(&e);
        assert!(l.iter().any(|x| x.starts_with("wallet reclaim")), "{l:?}");
        assert!(!l.iter().any(|x| x == "wallet settle \"\""), "{l:?}");
        assert!(r["overcharged"].as_u64().unwrap() > 0 || r["cost"].as_u64().unwrap() <= 2);
    }

    #[test]
    fn a_node_claiming_it_charged_in_full_does_not_burn_unspent_coins() {
        // RS-1: a 409 or an empty 200 from the node is not the mint's word; unspent coins come back
        for refund in [(409, None), (200, None)] {
            let (e, _d) = engine(Fake { change: None, refund, ..fake() });
            let r = e.chat(&req()).unwrap();
            let l = log(&e);
            assert!(l.iter().any(|x| x.starts_with("wallet reclaim")), "{l:?}");
            assert!(!l.iter().any(|x| x == "wallet settle \"\""), "{l:?}");
            assert_eq!(r["cost"], 0, "{r}");
        }
    }

    #[test]
    fn a_node_that_kept_the_first_payment_is_not_paid_again() {
        // RS-2: 402 after taking (part of) the coins: no second payment
        for kept in [0, 1] {
            let (e, _d) = engine(Fake { want_msat: Some(7_500), kept_back: Some(kept), ..fake() });
            let r = e.chat(&req());
            assert!(r.is_err(), "kept {kept}: {r:?} {:?}", log(&e));
            let l = log(&e);
            assert_eq!(l.iter().filter(|x| x.starts_with("wallet spend")).count(), 1, "{l:?}");
        }
    }

    #[test]
    fn an_unreachable_refund_keeps_the_payment_open() {
        // R1: no answer from the refund endpoint is not "the node never saw it"
        let (e, _d) = engine(Fake { lose_answer: true, refund_down: true, ..fake() });
        assert!(e.chat(&req()).is_err());
        let l = log(&e);
        assert!(!l.iter().any(|x| x.starts_with("wallet reclaim")), "{l:?}");
        assert!(e.st.lock().unwrap().paid_to.contains_key("TOKEN1"));
    }

    #[test]
    fn refresh_with_no_node_answering_does_not_hang() {
        // R3: used to deadlock on the seen lock
        let (e, _d) = engine(Fake { down: true, ..fake() });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|sc| {
            sc.spawn(|| {
                let r = e.refresh();
                tx.send(r).unwrap();
            });
            assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)), Ok(false));
        });
    }

    #[test]
    fn unusable_change_asks_the_paid_node_for_the_refund() {
        // RS-R2-1: garbage change is not a write-off; the node that was paid is asked
        let (e, _d) = engine(Fake { change: Some("GARBAGE".into()), refund: (404, None), ..fake() });
        let _ = e.chat(&req());
        let l = log(&e);
        assert!(l.iter().any(|x| x.contains("/v1/balance/refund TOKEN1")), "{l:?}");
        assert!(l.iter().any(|x| x.starts_with("wallet reclaim")), "{l:?}");
        assert_eq!(e.st.lock().unwrap().spent, 0, "the mint gave every coin back");
    }

    #[test]
    fn a_trailing_dot_is_no_way_around_the_node_check() {
        for bad in ["https://127.0.0.1.", "https://localhost.", "https://169.254.169.254.", "https://0x7f.0.0.1.", "https://a..b.com"] {
            assert!(check_node(bad).is_err(), "{bad}");
        }
        assert!(check_node("https://routstr.example.org.").is_ok());
    }

    #[test]
    fn an_absurd_price_is_refused_and_prepay_never_wraps() {
        assert!(Price::from(&json!({ "prompt": 1e300, "completion": 1.0 })).is_none());
        let p = Price { prompt: 1e18, completion: 1e18, request: 0.0 };
        assert_eq!(prepay(p, &outgoing(&req(), 1024).unwrap()), u64::MAX);
    }

    #[test]
    fn a_refusal_still_collects_the_change() {
        let (e, _d) = engine(Fake { status: 502, ..fake() });
        let err = e.chat(&req()).unwrap_err();
        assert!(err.contains("upstream down"), "{err}");
        assert!(log(&e).iter().any(|x| x.starts_with("wallet settle")));
    }

    #[test]
    fn too_expensive_is_refused_before_paying() {
        let (mut e, _d) = engine(fake());
        e.cfg.max_per_request = 1;
        assert!(e.chat(&req()).unwrap_err().contains("could cost"));
        assert!(!log(&e).iter().any(|x| x.starts_with("wallet spend")));
    }

    #[test]
    fn change_survives_a_failed_settle() {
        let (e, d) = engine(fake());
        *e.deps.settle_fails.lock().unwrap() = true;
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["changePending"], true);
        let disk: State = serde_json::from_slice(&std::fs::read(d.path().join("s.json")).unwrap()).unwrap();
        assert_eq!(disk.unsettled.get("TOKEN1").map(String::as_str), Some("CHANGE"));
        *e.deps.settle_fails.lock().unwrap() = false;
        assert_eq!(e.collect("TOKEN1", "CHANGE"), Some(3));
        let st = e.st.lock().unwrap();
        assert!(st.unsettled.is_empty() && st.owed.is_empty());
    }

    #[test]
    fn an_unreachable_node_costs_nothing() {
        struct Down(M<Vec<String>>);
        impl Deps for Down {
            fn http(&self, _m: &str, url: &str, _h: &[(String, String)], _b: &[u8], iso: &str) -> Result<Answer, String> {
                if iso.starts_with("chat-") {
                    self.0.lock().unwrap().push(url.to_string());
                    return Err("Failed to obtain hidden service circuit".into());
                }
                let body = if url.ends_with("/v1/info") { r#"{"mints":["https://mint.minibits.cash/Bitcoin"]}"#.to_string() } else { MODELS.to_string() };
                Ok(Answer { status: 200, headers: vec![], body: body.into_bytes() })
            }
            fn wallet(&self, method: &str, _a: &[Value]) -> Result<Value, String> {
                Err(format!("no wallet call expected: {method}"))
            }
        }
        let d = tempfile::tempdir().unwrap();
        let cfg = Config { nodes: vec![node("A", &["http://a.onion", "https://a.example.org"]), node("B", &["http://b.onion"])], ..Config::default() };
        let e = Engine::open(Down(M::new(vec![])), cfg, d.path().join("s.json")).unwrap();
        e.st.lock().unwrap().grant = Some("G".into());
        let err = e.chat(&req()).unwrap_err();
        assert!(err.contains("nothing was spent") && err.contains("A: can't be reached") && err.contains("B: can't be reached"), "{err}");
        assert_eq!(e.deps.0.lock().unwrap().len(), 6, "twice at each address of each node");
    }

    #[test]
    fn an_unreachable_onion_falls_back_to_the_nodes_other_address() {
        struct Half(M<Vec<String>>);
        impl Deps for Half {
            fn http(&self, m: &str, url: &str, _h: &[(String, String)], _b: &[u8], _i: &str) -> Result<Answer, String> {
                self.0.lock().unwrap().push(format!("{m} {url}"));
                if url.contains(".onion") {
                    return Err("Failed to obtain hidden service circuit".into());
                }
                let body = if url.ends_with("/v1/info") { r#"{"mints":["https://mint.minibits.cash/Bitcoin"]}"#.to_string() } else if url.ends_with("/v1/models") { MODELS.to_string() } else {
                    json!({ "choices": [{ "message": { "role": "assistant", "content": "Prague" } }], "usage": { "prompt_tokens": 5, "completion_tokens": 1 } }).to_string()
                };
                let headers = if url.ends_with("/chat/completions") { vec![("x-cashu".to_string(), "CHANGE".to_string())] } else { vec![] };
                Ok(Answer { status: 200, headers, body: body.into_bytes() })
            }
            fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
                match method {
                    "spend" => Ok(json!({ "token": "TOKEN", "amount": args[1].as_u64().unwrap() })),
                    "settle" => Ok(json!({ "amount": 1 })),
                    _ => Err(format!("unexpected {method}")),
                }
            }
        }
        let d = tempfile::tempdir().unwrap();
        let cfg = one(&["http://abc.onion", "https://node.example.org"]);
        let e = Engine::open(Half(M::new(vec![])), cfg, d.path().join("s.json")).unwrap();
        e.st.lock().unwrap().grant = Some("G".into());
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["response"]["choices"][0]["message"]["content"], "Prague");
        let log = e.deps.0.lock().unwrap().clone();
        assert!(log.iter().any(|l| l == "POST https://node.example.org/v1/chat/completions"), "{log:?}");
        assert!(!log.iter().any(|l| l.starts_with("POST http://abc.onion")), "{log:?}");
        // the address that answered is tried first next time
        assert_eq!(e.addrs(0)[0], "https://node.example.org");
    }

    #[test]
    fn a_provider_failure_refund_in_the_body_is_collected() {
        struct Up(M<Vec<String>>);
        impl Deps for Up {
            fn http(&self, m: &str, url: &str, _h: &[(String, String)], _b: &[u8], _i: &str) -> Result<Answer, String> {
                self.0.lock().unwrap().push(format!("{m} {url}"));
                if url.ends_with("/chat/completions") {
                    let body = json!({ "error": { "message": "Error forwarding request to upstream", "type": "upstream_error", "upstream_status": 503, "refund_token": "cashuBREFUND" } });
                    return Ok(Answer { status: 502, headers: vec![], body: body.to_string().into_bytes() });
                }
                let body = if url.ends_with("/v1/info") { r#"{"mints":["https://mint.minibits.cash/Bitcoin"]}"#.to_string() } else { MODELS.to_string() };
                Ok(Answer { status: 200, headers: vec![], body: body.into_bytes() })
            }
            fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
                self.0.lock().unwrap().push(format!("wallet {method} {}", args.get(1).map(|a| a.to_string()).unwrap_or_default()));
                match method {
                    "spend" => Ok(json!({ "token": "TOKEN", "amount": args[1].as_u64().unwrap() })),
                    "settle" => Ok(json!({ "amount": args[1].as_str().map_or(0, |_| 7) })),
                    _ => Err(format!("unexpected {method}")),
                }
            }
        }
        let d = tempfile::tempdir().unwrap();
        let e = Engine::open(Up(M::new(vec![])), one(&["http://n.onion"]), d.path().join("s.json")).unwrap();
        e.st.lock().unwrap().grant = Some("G".into());
        let err = e.chat(&req()).unwrap_err();
        assert!(err.contains("provider couldn't answer (HTTP 503)") && err.contains("nothing was spent"), "{err}");
        let log = e.deps.0.lock().unwrap().clone();
        assert!(log.iter().any(|l| l == "wallet settle \"cashuBREFUND\""), "{log:?}");
        assert!(!log.iter().any(|l| l.ends_with("/v1/balance/refund")), "no extra round trip: {log:?}");
    }

    #[test]
    fn cancel_before_paying_costs_nothing() {
        let (e, _d) = engine(fake());
        assert_eq!(e.chat_cancellable(&req(), &|| true).unwrap_err(), "cancelled");
        // only a read of the grant (status) may happen; nothing is paid or taken
        assert!(!log(&e).iter().any(|l| l.starts_with("wallet") && !l.starts_with("wallet status")), "{:?}", log(&e));
    }

    #[test]
    fn a_grant_for_another_mint_is_replaced() {
        struct W(M<Vec<String>>);
        impl Deps for W {
            fn http(&self, _m: &str, url: &str, _h: &[(String, String)], _b: &[u8], _i: &str) -> Result<Answer, String> {
                let body = if url.ends_with("/v1/info") { r#"{"mints":["https://mint.minibits.cash/Bitcoin"]}"#.to_string() } else { MODELS.to_string() };
                Ok(Answer { status: 200, headers: vec![], body: body.into_bytes() })
            }
            fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
                self.0.lock().unwrap().push(format!("{method} {}", args.first().map(|a| a.to_string()).unwrap_or_default()));
                match method {
                    "status" => Ok(json!({ "grants": [{ "id": "OLD", "mint": "http://other.onion:3338", "unit": "credit", "state": "active" }], "pending": [] })),
                    "request_grant" => Ok(json!({ "grant": { "id": "NEW", "state": "pending" } })),
                    _ => Err(format!("unexpected {method}")),
                }
            }
        }
        let d = tempfile::tempdir().unwrap();
        let e = Engine::open(W(M::new(vec![])), Config::default(), d.path().join("s.json")).unwrap();
        e.st.lock().unwrap().grant = Some("OLD".into());
        assert!(!e.refresh());
        assert_eq!(e.st.lock().unwrap().grant.as_deref(), Some("NEW"));
        // It offers the wallet every mint the node takes (the user picks one), URLs as the node wrote them.
        assert!(e.deps.0.lock().unwrap().iter().any(|l| l.starts_with("request_grant \"[") && l.contains("mint.minibits.cash/Bitcoin")), "{:?}", e.deps.0.lock().unwrap());
    }

    #[test]
    fn describe_asks_for_setup() {
        let (e, _d) = engine(fake());
        let d = e.describe();
        assert_eq!(d["ready"], false);
        assert_eq!(d["privacy"], "standard");
        let labels: Vec<_> = d["setup"].as_array().unwrap().iter().map(|s| s["label"].as_str().unwrap().to_string()).collect();
        assert!(labels.contains(&"Allow it to pay".to_string()) && !labels.contains(&"Fund it".to_string()), "{labels:?}");
        // Once allowed, it says where to top up: the mint the user picked.
        *e.grant_seen.lock().unwrap() = json!({ "state": "active", "mint": "https://cashu.cz" });
        let d = e.describe();
        let fund = d["setup"].as_array().unwrap().iter().find(|s| s["label"] == "Fund it").cloned().unwrap();
        assert_eq!(fund["value"], "https://cashu.cz");
    }

    #[test]
    fn settings_pick_own_nodes_and_can_leave_the_public_list_out() {
        let base = Config::default();
        let s = base.settings();
        assert_eq!(s[0]["key"], "nodes");
        assert_eq!(s[1]["value"], true, "no nodes of my own: the public list is used");
        assert_eq!(s[2]["value"], 200);

        // My node first, then the public ones.
        let c = base.with_settings(&json!({ "nodes": "http://mine.onion  https://mine.example.org\n\n" })).unwrap();
        let l = c.node_list();
        assert_eq!(l[0].urls, vec!["http://mine.onion", "https://mine.example.org"]);
        assert_eq!(l.len(), 1 + builtin_nodes().len());
        assert_eq!(c.settings()[0]["value"], "http://mine.onion https://mine.example.org");

        // Only mine.
        let only = c.with_settings(&json!({ "publicNodes": false, "maxPerRequest": 500 })).unwrap();
        assert_eq!(only.node_list().len(), 1);
        assert_eq!(only.max_per_request, 500);
        assert_eq!(only.settings()[1]["value"], false);

        // What would leave no node, or point inside a network, or isn't a setting, is refused.
        assert!(only.with_settings(&json!({ "nodes": "" })).unwrap_err().contains("No node left"));
        assert!(base.with_settings(&json!({ "nodes": "http://127.0.0.1:8000" })).unwrap_err().contains("line 1"));
        assert!(base.with_settings(&json!({ "nodes": "http://[fdb0::1]:8000" })).is_err());
        assert!(base.with_settings(&json!({ "maxPerRequest": 0 })).is_err());
        assert!(base.with_settings(&json!({ "maxPerRequest": MAX_PER_REQUEST + 1 })).is_err());
        assert!(base.with_settings(&json!({ "mint": "https://evil.example.org" })).is_err());

        // A config.json from before: nodes listed and no `builtin` means only those, as it did.
        let old: Config = serde_json::from_value(json!({ "nodes": [{ "urls": ["http://old.onion"] }] })).unwrap();
        assert_eq!(old.node_list().len(), 1);
        // The older single node shows in the list and is kept when saved.
        let legacy = Config { node: "http://legacy.onion".into(), alternates: vec!["https://legacy.example.org".into()], ..Config::default() };
        let v = legacy.settings()[0]["value"].as_str().unwrap().to_string();
        let saved = legacy.with_settings(&json!({ "nodes": v })).unwrap();
        assert_eq!(saved.node, "");
        assert_eq!(saved.node_list()[0].urls, vec!["http://legacy.onion", "https://legacy.example.org"]);
    }

    #[test]
    fn the_node_list_keeps_public_addresses_once() {
        let cfg = Config {
            node: "http://legacy.onion".into(),
            nodes: vec![node("bad", &["http://127.0.0.1:8000", "http://169.254.169.254.nip.io"]), node("A", &["https://a.example.org/", "http://a.onion", "https://a.example.org"]), node("dup", &["http://a.onion"])],
            ..Config::default()
        };
        let l = cfg.node_list();
        assert_eq!(l.len(), 2, "{l:?}");
        assert_eq!(l[0].urls, vec!["http://legacy.onion"]);
        assert_eq!(l[1].urls, vec!["https://a.example.org", "http://a.onion"]);
        assert!(Config::default().node_list().len() >= 5);
    }

    /// Two nodes: `fails` answers with a provider failure (all coins back), the other with Paris.
    struct Two {
        log: M<Vec<String>>,
        fails: &'static str,
        mints_b: &'static str,
        /// `supported_parameters` node A lists for "m" (none: the field is left out).
        params_a: Option<&'static str>,
    }
    impl Deps for Two {
        fn http(&self, m: &str, url: &str, h: &[(String, String)], _b: &[u8], _i: &str) -> Result<Answer, String> {
            let paid = h.iter().find(|(k, _)| k == "x-cashu").map(|(_, v)| v.clone()).unwrap_or_default();
            self.log.lock().unwrap().push(format!("{m} {url} {paid}"));
            let mints = if url.contains("b.example.org") { self.mints_b } else { r#"["https://cashu.cz"]"# };
            if url.ends_with("/v1/info") {
                return Ok(Answer { status: 200, headers: vec![], body: format!(r#"{{"mints":{mints}}}"#).into_bytes() });
            }
            if url.ends_with("/v1/models") {
                // a.example.org is cheaper, so it is tried first
                let p = if url.contains("a.example.org") { "0.0001" } else { "0.001" };
                let sp = match (url.contains("a.example.org"), self.params_a) {
                    (true, Some(l)) => format!(r#","supported_parameters":{l}"#),
                    _ => String::new(),
                };
                return Ok(Answer { status: 200, headers: vec![], body: format!(r#"{{"data":[{{"id":"m"{sp},"sats_pricing":{{"prompt":{p},"completion":{p}}}}},{{"id":"only-{}","sats_pricing":{{"prompt":0.001,"completion":0.001}}}}]}}"#, if url.contains("a.") { "a" } else { "b" }).into_bytes() });
            }
            if url.ends_with("/v1/balance/refund") {
                return Ok(Answer { status: 404, headers: vec![], body: b"{}".to_vec() });
            }
            if url.contains(self.fails) {
                let body = json!({ "error": { "type": "upstream_error", "upstream_status": 402, "refund_token": format!("cashuB{paid}") } });
                return Ok(Answer { status: 502, headers: vec![], body: body.to_string().into_bytes() });
            }
            let body = json!({ "choices": [{ "message": { "role": "assistant", "content": "Paris" } }], "usage": { "prompt_tokens": 5, "completion_tokens": 1 } });
            Ok(Answer { status: 200, headers: vec![("x-cashu".into(), "CHANGE".into())], body: body.to_string().into_bytes() })
        }
        fn wallet(&self, method: &str, args: &[Value]) -> Result<Value, String> {
            let mut log = self.log.lock().unwrap();
            log.push(format!("wallet {method} {}", args.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(" ")));
            let n = log.iter().filter(|l| l.starts_with("wallet spend")).count();
            match method {
                "spend" => Ok(json!({ "token": format!("TOKEN{n}"), "amount": args[1] })),
                // a refund in the error body is all of the payment
                "settle" if args[1].as_str().is_some_and(|c| c.starts_with("cashuB")) => Ok(json!({ "amount": 1000 })),
                "settle" => Ok(json!({ "amount": 0 })),
                "reclaim" => Ok(json!({ "amount": 1000 })),
                "status" => Ok(json!({ "grants": [{ "id": "G", "state": "active", "mint": "https://cashu.cz" }] })),
                _ => Err(format!("unexpected {method}")),
            }
        }
    }

    #[test]
    fn right_after_a_start_only_nodes_that_take_the_grants_mint_are_tried() {
        // The grant's mint isn't known yet (no refresh has run); B doesn't take cashu.cz.
        let (e, _d) = two("a.example.org", r#"["https://mint.minibits.cash/Bitcoin"]"#);
        *e.grant_seen.lock().unwrap() = Value::Null;
        let err = e.chat(&req()).unwrap_err();
        let log = e.deps.log.lock().unwrap().clone();
        assert!(!log.iter().any(|l| l.contains("b.example.org/v1/chat")), "B was handed coins it can't take: {log:?}");
        assert!(err.contains("nothing was spent") || err.contains("couldn't answer"), "{err}");
    }

    fn two(fails: &'static str, mints_b: &'static str) -> (Engine<Two>, tempfile::TempDir) {
        let d = tempfile::tempdir().unwrap();
        let cfg = Config { nodes: vec![node("A", &["https://a.example.org"]), node("B", &["https://b.example.org"])], ..Config::default() };
        let e = Engine::open(Two { log: M::new(vec![]), fails, mints_b, params_a: None }, cfg, d.path().join("s.json")).unwrap();
        e.st.lock().unwrap().grant = Some("G".into());
        *e.grant_seen.lock().unwrap() = json!({ "state": "active", "mint": "https://cashu.cz/" });
        (e, d)
    }

    #[test]
    fn a_failing_provider_hands_the_request_to_another_node() {
        let (e, _d) = two("a.example.org", r#"["https://cashu.cz"]"#);
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["response"]["choices"][0]["message"]["content"], "Paris");
        assert_eq!(r["node"], "B");
        let log = e.deps.log.lock().unwrap().clone();
        let posts: Vec<_> = log.iter().filter(|l| l.starts_with("POST") && l.contains("/chat/")).collect();
        assert!(posts[0].starts_with("POST https://a.example.org") && posts[1].starts_with("POST https://b.example.org"), "{log:?}");
        assert!(log.iter().any(|l| l == "wallet settle \"TOKEN1\" \"cashuBTOKEN1\""), "{log:?}");
        assert_eq!(e.st.lock().unwrap().spent, 0 + r["cost"].as_u64().unwrap());
        assert!(e.st.lock().unwrap().paid_to.is_empty(), "settled payments forget their node");
        // A, which just failed, is tried after B next time
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["node"], "B");
    }

    #[test]
    fn only_nodes_that_take_the_grants_mint_are_used() {
        let (e, _d) = two("nothing", r#"["https://mint.minibits.cash/Bitcoin"]"#);
        e.fetch_due(false);
        let ids: Vec<String> = e.models().unwrap().as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect();
        assert_eq!(ids, vec!["m", "only-a"], "B doesn't take cashu.cz");
        assert_eq!(e.models().unwrap()[0]["via"], json!(["A"]));
        let err = e.chat(&json!({ "model": "only-b", "messages": [{ "role": "user", "content": "x" }] })).unwrap_err();
        assert!(err.contains("don't take coins from your mint") && err.contains("B"), "{err}");
        assert!(!e.deps.log.lock().unwrap().iter().any(|l| l.starts_with("wallet spend")));
        // the grant offers every mint some node takes
        assert_eq!(Engine::<Two>::mint_choices(&e.offers("")), vec!["https://cashu.cz", "https://mint.minibits.cash/Bitcoin"]);
        let d = e.describe();
        assert_eq!(d["name"], "Routstr (A)");
    }

    #[test]
    fn each_model_names_its_nodes_cheapest_first() {
        let (e, _d) = two("nothing", r#"["https://cashu.cz"]"#);
        e.fetch_due(false);
        let ms = e.models().unwrap();
        let m = ms.as_array().unwrap().iter().find(|m| m["id"] == "m").unwrap();
        assert_eq!(m["via"], json!(["A", "B"]), "{m}");
        assert_eq!(m["price"]["in"], 100.0, "the cheapest node's price");
    }

    #[test]
    fn a_refund_is_asked_for_where_the_coins_went() {
        let (e, _d) = two("nothing", r#"["https://cashu.cz"]"#);
        e.fetch_due(false);
        e.st.lock().unwrap().paid_to.insert("T".into(), "https://b.example.org".into());
        e.recover("T");
        let log = e.deps.log.lock().unwrap().clone();
        assert!(log.iter().any(|l| l == "POST https://b.example.org/v1/balance/refund T"), "{log:?}");
        assert!(!log.iter().any(|l| l.starts_with("POST https://a.example.org/v1/balance")), "{log:?}");
    }

    fn tools_req() -> Value {
        json!({ "model": "m", "max_tokens": 100, "tool_choice": "auto", "parallel_tool_calls": false,
            "tools": [{ "type": "function", "function": { "name": "weather", "description": "the weather in a city", "parameters": { "type": "object", "properties": { "city": { "type": "string" } } } } }],
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": "weather in Brno?", "name": "me" },
                { "role": "assistant", "content": null, "tool_calls": [{ "id": "call_0", "type": "function", "function": { "name": "weather", "arguments": "{\"city\":\"Brno\"}" }, "x": 1 }] },
                { "role": "tool", "tool_call_id": "call_0", "content": "sunny", "name": "weather" }
            ] })
    }

    #[test]
    fn tool_requests_leave_whole() {
        let o = outgoing(&tools_req(), 1024).unwrap();
        assert_eq!(o["tools"], tools_req()["tools"]);
        assert_eq!(o["tool_choice"], "auto");
        assert_eq!(o["parallel_tool_calls"], false);
        assert_eq!(o["messages"][1], json!({ "role": "user", "content": "weather in Brno?" }), "a user's name stays home");
        assert_eq!(o["messages"][2], json!({ "role": "assistant", "content": null, "tool_calls": [{ "id": "call_0", "type": "function", "function": { "name": "weather", "arguments": "{\"city\":\"Brno\"}" } }] }));
        assert_eq!(o["messages"][3], json!({ "role": "tool", "content": "sunny", "tool_call_id": "call_0" }));
        assert_eq!(o["stream"], false);
        // legacy functions
        let f = outgoing(&json!({ "model": "m", "functions": [{ "name": "f", "parameters": {} }], "function_call": { "name": "f" },
            "messages": [{ "role": "user", "content": "x" }, { "role": "assistant", "content": null, "function_call": { "name": "f", "arguments": "{}" } }, { "role": "function", "name": "f", "content": "1" }] }), 1024).unwrap();
        assert_eq!(f["functions"][0]["name"], "f");
        assert_eq!(f["messages"][2], json!({ "role": "function", "content": "1", "name": "f" }));
        // an empty tool list is no tools; "auto" without tools says nothing
        let e = outgoing(&json!({ "model": "m", "tools": [], "tool_choice": "auto", "parallel_tool_calls": true, "messages": [{ "role": "user", "content": "x" }] }), 1024).unwrap();
        assert!(e.get("tools").is_none() && e.get("tool_choice").is_none() && e.get("parallel_tool_calls").is_none(), "{e}");
        assert!(!wants_tools(&e));
        let bad = |m: Value| outgoing(&json!({ "model": "m", "messages": m }), 1024).is_err();
        assert!(bad(json!([{ "role": "tool", "content": "x" }])), "a tool message names its call");
        assert!(bad(json!([{ "role": "assistant", "content": null }])), "an assistant without calls has text");
        assert!(bad(json!([{ "role": "assistant", "content": null, "tool_calls": [{ "id": "c" }] }])));
        assert!(bad(json!([{ "role": "assistant", "content": null, "tool_calls": [] }])));
        assert!(bad(json!([{ "role": "user", "content": [{ "type": "image_url" }] }])));
        assert!(bad(json!([{ "role": "developer", "content": "x" }])));
        let too_many: Vec<Value> = (0..129).map(|i| json!({ "type": "function", "function": { "name": format!("f{i}") } })).collect();
        assert!(outgoing(&json!({ "model": "m", "tools": too_many, "messages": [{ "role": "user", "content": "x" }] }), 1024).is_err());
        let big = json!([{ "type": "function", "function": { "name": "f", "description": "x".repeat(70_000) } }]);
        assert!(outgoing(&json!({ "model": "m", "tools": big, "messages": [{ "role": "user", "content": "x" }] }), 1024).is_err());
        assert!(outgoing(&json!({ "model": "m", "tool_choice": { "type": "function", "function": { "name": "f" } }, "messages": [{ "role": "user", "content": "x" }] }), 1024).is_err(), "a named tool that isn't there");
        assert!(outgoing(&json!({ "model": "m", "response_format": { "type": "xml" }, "messages": [{ "role": "user", "content": "x" }] }), 1024).is_err());
    }

    #[test]
    fn prepay_counts_tools_and_calls() {
        let p = Price { prompt: 0.01, completion: 0.0, request: 0.0 };
        let plain = json!({ "messages": [{ "role": "user", "content": "x" }], "max_tokens": 1 });
        let mut with = plain.clone();
        with["tools"] = json!([{ "type": "function", "function": { "name": "f", "description": "y".repeat(3000) } }]);
        assert!(prompt_tokens(&with) >= prompt_tokens(&plain) + 1000, "the tool definitions are read too");
        let call = json!({ "messages": [{ "role": "assistant", "content": null, "tool_calls": [{ "id": "c", "type": "function", "function": { "name": "f", "arguments": "z".repeat(3000) } }] }], "max_tokens": 1 });
        assert!(prompt_tokens(&call) >= 1000);
        assert!(prepay(p, &with) > prepay(p, &plain) + 9);
    }

    #[test]
    fn a_tool_call_comes_back_whole() {
        let (e, _d) = engine(fake());
        let r = e.chat(&tools_req()).unwrap();
        let m = &r["response"]["choices"][0]["message"];
        assert_eq!(m["tool_calls"][0]["function"]["name"], "weather", "{r}");
        assert_eq!(m["tool_calls"][0]["function"]["arguments"], "{\"city\":\"Brno\"}");
        assert_eq!(r["response"]["choices"][0]["finish_reason"], "tool_calls");
        let ms = e.models().unwrap();
        assert_eq!(ms[0]["tools"], true, "a node that doesn't list supported_parameters passes tools on");
        assert_eq!(ms[0]["jsonSchema"], false);
    }

    #[test]
    fn model_caps_follow_supported_parameters() {
        assert_eq!(model_caps(&json!({})), (true, false));
        assert_eq!(model_caps(&json!({ "supported_parameters": ["tools", "tool_choice", "structured_outputs"] })), (true, true));
        assert_eq!(model_caps(&json!({ "supported_parameters": ["temperature", "response_format"] })), (false, true));
        assert_eq!(model_caps(&json!({ "supported_parameters": [] })), (false, false));
    }

    #[test]
    fn tool_requests_go_only_to_nodes_whose_model_takes_tools() {
        // A is cheaper but its "m" lists no tools: a tool request goes to B, a plain one to A
        let (mut e, _d) = two("nothing", r#"["https://cashu.cz"]"#);
        e.deps.params_a = Some(r#"["temperature","max_tokens"]"#);
        e.fetch_due(false);
        let m = e.models().unwrap().as_array().unwrap().iter().find(|m| m["id"] == "m").unwrap().clone();
        assert_eq!(m["tools"], true, "B passes them on: {m}");
        let mut t = req();
        t["tools"] = json!([{ "type": "function", "function": { "name": "f" } }]);
        assert_eq!(e.chat(&t).unwrap()["node"], "B");
        assert_eq!(e.chat(&req()).unwrap()["node"], "A");
        // only A has only-a, and it takes no tools there either? (it lists nothing: tools pass)
        let mut s = req();
        s["response_format"] = json!({ "type": "json_schema", "json_schema": { "name": "x", "schema": {} } });
        let err = e.chat(&s).unwrap_err();
        assert!(err.contains("json_schema"), "{err}");
    }

    #[test]
    fn a_model_no_node_takes_tools_for_says_so() {
        let (mut e, _d) = two("nothing", r#"["https://mint.minibits.cash/Bitcoin"]"#);
        e.deps.params_a = Some("[]");
        e.fetch_due(false);
        // B doesn't take the grant's mint, so "m" is A's alone, without tools
        let m = e.models().unwrap().as_array().unwrap().iter().find(|m| m["id"] == "m").unwrap().clone();
        assert_eq!(m["tools"], false, "{m}");
    }

    #[test]
    fn change_spent_elsewhere_counts_as_spent() {
        let (e, _d) = engine(Fake { change: Some("SPENT".into()), ..fake() });
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["response"]["choices"][0]["message"]["content"], "Paris");
        let st = e.st.lock().unwrap().clone();
        assert!(st.unsettled.is_empty() && st.paid_to.is_empty() && st.owed.is_empty(), "{st:?}");
        assert_eq!(r["changePending"], false);
        assert_eq!(st.overcharged, 1, "the node kept the change: {st:?}");
        assert_eq!(st.spent, r["cost"].as_u64().unwrap(), "{st:?}");
        assert!(!log(&e).iter().any(|l| l.contains("/v1/balance/refund") || l.starts_with("wallet reclaim")), "the wallet closed the payment: nothing to ask for");
    }

    #[test]
    fn a_busy_wallet_leaves_the_change_for_later() {
        let (e, _d) = engine(Fake { change: Some("BUSY".into()), ..fake() });
        let r = e.chat(&req()).unwrap();
        assert_eq!(r["changePending"], true, "{r}");
        let st = e.st.lock().unwrap().clone();
        assert_eq!(st.unsettled.values().next().map(String::as_str), Some("BUSY"), "kept to settle again");
    }
}
