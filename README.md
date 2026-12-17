# Routstr for Logos Basecamp

`routstr_core` is an [AI Gateway](https://github.com/vpavlin/ai-gateway-basecamp) connector for
[Routstr](https://routstr.com), an open market of AI nodes paid with Cashu e-cash.

- **No account and no API key.** Each answer is paid per request with sats from
  [Cashu Wallet](https://github.com/vpavlin/cashu-wallet-basecamp), within a weekly limit you approve.
  The node sends the change back.
- **Over Tor.** Requests reach the nodes through `tor_module`, so a node learns neither who asked
  nor an account.
- **Any node will do.** Routstr knows several nodes. A request goes to one that has the model and
  takes your mint, and on to another when a node can't be reached or its provider fails. A failed
  try costs nothing.

**What it doesn't protect:** the node, and the AI provider behind it, read your prompt. AI Gateway
labels Routstr models as *Standard* privacy for that reason.

Status: **0.2.5**, published in vpavlin's Logos Modules catalog for Linux x86_64, Linux arm64 and
macOS (Apple Silicon).

## Use it

1. In Basecamp, install **AI Gateway**, **Routstr** and **Cashu Wallet**. Routstr brings
   `tor_module` and `cashu_wallet_module` with it.
2. Put a few sats in Cashu Wallet: **Top up**, pick a mint, pay the Lightning invoice. A short
   answer costs about a sat. Most nodes accept Minibits and Cuba Bitcoin; each node lists the mints it takes in its `/v1/info`.
3. In AI Gateway, add **Routstr** under remote providers. Cashu Wallet then asks you to let Routstr
   spend. Pick the mint where you have sats and allow it.
4. Pick a Routstr model in AI Gateway. The answer shows which node replied.

If Routstr was installed while AI Gateway was running, restart Basecamp, or load `routstr_core` in
the Package Manager.

## How it works

- The connector speaks `ai-connector/1` to `ai_gateway_core`. The calls are
  `describe`, `models`, `chat`, `job`, `cancel`, `refresh` and `configure` (see `rust-lib/src/glue.rs`).
  `describe` lists the connector's `settings`; AI Gateway shows them on the connector's card and
  sends a change to `configure`.
- A request is an OpenAI-style chat request sent to a node's `/v1/chat/completions` with a Cashu
  token in the `X-Cashu` header (RIP-01). The change comes back in the same header. Change that got
  lost is asked for again at `/v1/balance/refund`.
- It pays through a **grant** in Cashu Wallet: by default up to 1000 sat per week, at most 200 sat
  per request. It can spend nothing else in the wallet and sees nothing else of it.
- Nodes are tried only if they accept the grant's mint (from their `/v1/info`).

### Settings

AI Gateway → Connectors → Routstr → **Settings**:

| Setting | Default | Meaning |
|---|---|---|
| My nodes | – | nodes to use first, one per line (`https://…` or `http://….onion`; another address of the same node after a space on the same line) |
| Also use the public nodes | on | the built-in list of public nodes; off: only your nodes answer |
| Most per answer | 200 sat | the most one request may cost (a node is prepaid for the longest answer, change comes back) |

A change is saved at once and in use as soon as no request is running.

The connector keeps them in `config.json` in its data folder (`module_data/routstr_core/…`), which
also takes a few settings without a field: `mint` (only pay from this mint), `weeklyLimit` (the grant
it asks Cashu Wallet for, 1000 sat) and `defaultMaxTokens` (1024, when the caller doesn't say).

## Run a node (sell inference)

To sell inference from your own model or provider credits on Routstr, run routstr-core with
AI Gateway in front of the model: [docs/run-a-node.md](docs/run-a-node.md)
([ADR 0002](docs/adr/0002-node-reuses-routstr-core.md)).

## Build and test

Nix with flakes. The builder is logos-module-builder 0.4.0 (Basecamp 0.4.x).

```sh
cd routstr_core
nix build .#lgx-portable        # the package Basecamp installs
cd rust-lib
cargo test --no-default-features --lib
```

CI builds the arm64 and macOS packages from tags (`arm64-<version>`, `darwin-<version>`).

## License

Dual-licensed under either **MIT** ([LICENSE-MIT](LICENSE-MIT)) or **Apache-2.0**
([LICENSE-APACHE](LICENSE-APACHE)) at your option, matching the Logos / Basecamp ecosystem.
