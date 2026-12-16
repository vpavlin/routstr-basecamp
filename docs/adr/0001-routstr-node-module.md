# ADR 0001: A Routstr node as a Logos module (`routstr_node`)

Status: **superseded** by [ADR 0002](0002-node-reuses-routstr-core.md) (2026-12-16): a node runs routstr-core; the engine below stays as a reference only.

## Context

`routstr_core` is the *buying* side: an AI Gateway connector that pays Routstr nodes per request
with Cashu e-cash over Tor. The *selling* side, a Routstr node, today means running
[routstr-core](https://github.com/Routstr/routstr-core), a Python server with its own database,
wallet and dashboard.

We want to find out whether a Logos user can sell inference from what they already have in
Basecamp: a local model (for example on a machine with a fast iGPU), or spare credits on a
provider such as Venice. The pieces mostly exist already:
- AI Gateway reaches local runtimes and remote providers through one API;
- Cashu Wallet holds e-cash;
- `tor_module` reaches the Tor network;
- `logosctl` runs modules headless on an always-on machine.

What the network looks like (self-reported node analytics, 30 days to 2026-12-15): about
5.3 M sats from about 154 k requests across 116 listed nodes, of which 7 earned anything. Most of
the revenue is resold hosted models. A node is an experiment, not an income.

## Decision

Build a separate core module, `routstr_node`, in this repository. It speaks the Routstr provider
API, serves inference through `ai_gateway_core` and is paid into Cashu Wallet. It is a new module,
not a mode of `routstr_core`: buying and selling have different callers, trust and state. Shared
code (the X-Cashu header, token parsing, pricing math) moves to a common crate when there is
something to share.

### What it does

| Need | How |
|---|---|
| Provider API | An HTTP server in the module: `/v1/models` (with prices), `/v1/info` (name, accepted mints, version), `/v1/chat/completions` paid with `X-Cashu`, change back in `X-Cashu`, and `/v1/balance/refund` for change that got lost. Compatible with what routstr-core serves, so existing clients work unchanged. |
| Inference | `ai_gateway_core` calls by name (a job per request), so any connector can back a model: a local llama.cpp/Ollama server, or Venice. The node exposes only the models its operator picks. |
| Capacity | A number of slots per model. A request that finds them all busy is turned away at once ("busy", HTTP 429) without taking payment, so the client moves to another node instead of waiting. This is the operator's control over speed and quality for each user. |
| Price | Per model: the upstream price (or a set price for a local model), a markup, and a minimum. The most a request may cost is taken up front; the rest comes back as change. Cost is reported in `x-routstr-cost` (RIP-05). |
| Payment | The incoming token is swapped at its mint before any inference runs, which is the double-spend check. Change is made from what was received. Only mints the operator lists are accepted. |
| Reachability | An https address, or an onion address. `tor_module` connects out only. Hosting an onion service needs an addition to it (Arti, the Tor library it uses, can host one) or, until then, a system Tor daemon. |
| Discovery | A Nostr provider announcement (kind 38421) so routstrd and other clients find the node. Later, Logos Service Discovery as well. |

### Payment state

Each paid request is written down before the token is swapped, in the same way that Cashu Wallet
writes down every mint call:

`received -> swapped -> answering -> charged (change made) | refunded`

A request that dies after the swap is refunded on restart: in full if nothing was delivered.
Change that the client never received can be claimed at `/v1/balance/refund`. This is the part
that routstr-core has hardened over many releases (its `x_cashu_settlement.py`). We follow its
states and its refund API, and we re-derive the edge cases instead of copying the code.

### Where the coins live

**MVP:** the node keeps the coins it received in its own small store, which it uses to make change.

**Then:** a *merchant* role in Cashu Wallet. The node hands incoming tokens to the wallet, and
may ask for change only from what the same request brought in. Its earnings then show up in the
wallet like any other coins. That is new money logic for the wallet, so it goes through the
wallet's invariants and audit process before it ships.

## Plan

1. **MVP, private test setup.** Pure engine (protocol, pricing, slots, payment state) with fakes
   for the gateway, mint and clock, the same way `routstr_core`'s engine is tested. Then the
   module, run under `logosctl`, with one local model behind AI Gateway, a test mint, and two
   clients: our `routstr_core` and routstrd.
2. **Audit** the payment path.
3. **Reachability and discovery:** onion service, Nostr announcement.
4. **Merchant role** in Cashu Wallet.
5. A **public experiment** on an always-on machine, with a local model and/or Venice credits.

For comparison, an operator can run routstr-core next to this module. That is quicker for
measuring demand, and nothing here depends on it.

## Risks and open questions

- **Money handling** is the risk: double spends, lost change, refunds after a crash. Hence the
  pure engine, the written-down state, and an audit before anything public.
- **Compatibility:** clients expect routstr-core's exact headers, errors (402 with
  `amount_required_msat` for "pay more") and `/v1/info` fields. We test against real clients.
- **Uptime:** a node should be always on. In practice it runs under `logosctl`, not in a desktop
  Basecamp.
- **Reselling a provider:** Venice's terms (section 7.3, November 2026) allow powering a service
  for third parties, but the operator must bind their users to equally protective terms and stays
  liable for them, and keys can be revoked at any time. Anonymous users make that the operator's
  risk. Use a separate key with a daily DIEM cap and USD spending off.
- **A spent provider quota** (for example Venice's daily cap) should take the model off the node's
  list until the cap resets, not answer 402 all day. That is also worth proposing for routstr-core.
