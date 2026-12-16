# ADR 0002: A node runs routstr-core; we build only the Logos pieces around it

Status: accepted (2026-12-16). Supersedes [ADR 0001](0001-routstr-node-module.md).

## Context

ADR 0001 proposed `routstr_node`, a Logos module that re-implements the Routstr provider side in
Rust. Its engine was built (`routstr_node/rust-lib`, 15 tests). Reviewing it showed the cost of
that choice:

- **The risky part is the money logic,** and routstr-core has already hardened it over many
  releases: lost change, refunds after a crash, double spends, mint outages, refund recovery
  (`routstr/payment/x_cashu_settlement.py`). Our first engine review found a real hole on the
  refund path. More would follow, each needing an audit.
- Re-implementing a working open-source node is exactly the not-invented-here we want to avoid.
  Our improvements should go to Routstr, where every node operator gets them.
- routstr-core already takes any OpenAI-compatible server as an upstream, can run as a Tor onion
  service, announces itself on Nostr, and has per-model pricing.

## Decision

An operator runs **routstr-core, unchanged**. Its upstream is whatever should be sold:

- **A local model** (e.g. Qwen 4 on llama.cpp or Ollama) goes **through AI Gateway's local
  endpoint**. AI Gateway 0.2.15 adds per-connector *answers at once* (`slots`): beyond the limit a
  request is refused as busy (HTTP 429) instead of waiting in the model's queue. routstr-core
  passes the 429 to the client, and the client moves to another node. This is the capacity control
  an operator needs for speed and quality per user.
- **Provider credits** (e.g. Venice) can go straight to the provider with a dedicated, capped key.
  AI Gateway is optional there.

We build only what is specific to Logos, each as a small piece next to routstr-core:

1. **Done:** connector slots in AI Gateway (core 0.2.15, view 0.4.10).
2. **A Logos Service Discovery announcer:** a headless module under `logosctl` that announces the
   node next to its Nostr announcement (see the parked notes on discovery).
3. **Later:** a Logos-token Cashu mint, so nodes can accept Logos tokens.

Node behaviour we want changed goes **upstream to routstr-core** as issues or PRs. The first
candidates:
- a spent provider quota (e.g. Venice's daily cap) should take the model off the node's list until
  the cap resets, instead of answering 402 all day;
- the other lessons from `routstr_core` listed in the parked upstream notes.

`routstr_node/rust-lib` stays in the repository as a reference and a compatibility test bed (it
encodes what a client may rely on). It is not built or shipped.

## Consequences

- The node keeps its own wallet (routstr-core's), not Cashu Wallet. Earnings are paid out from
  there.
- A node is a Python service with a database, run by an operator (Docker), not a one-click
  Basecamp module. A native module can come back later if one-click "share my GPU" turns out to
  matter. If it does, it should embed or follow routstr-core rather than fork its money logic.
- How to run one: [docs/run-a-node.md](../run-a-node.md).
