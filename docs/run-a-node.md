# Run a Routstr node with AI Gateway

How to sell inference from a model you run yourself, or from provider credits, on the
[Routstr](https://routstr.com) market. The node is [routstr-core](https://github.com/Routstr/routstr-core),
unchanged ([ADR 0002](adr/0002-node-reuses-routstr-core.md)). AI Gateway sits in front of a local
model and limits how many answers run at once.

```
Routstr clients ──Tor──▶ routstr-core (onion service) ──▶ AI Gateway local endpoint ──▶ llama.cpp / Ollama
                                         └──────────────▶ Venice (dedicated capped key)
```

**Status: experimental.** Nothing here has served real traffic yet.

## 1. The model, behind AI Gateway (local models)

1. Run the model server, e.g. `llama-server -m qwen4.gguf --parallel 2 --port 8080`.
   `--parallel` is how many answers it computes at once. More in parallel means more answers in
   total but slower ones each; measure on your machine.
2. In AI Gateway → Connectors, add **llama.cpp** (or Ollama) pointing at it, and set
   **Answers at once** to the same number as `--parallel`. A request beyond that gets "busy" at
   once (HTTP 429) instead of queueing, and the client tries another node.
3. AI Gateway → Settings → Local endpoint: turn it on and copy the URL and token. Requests with
   this token count as "local endpoint" in AI Gateway's usage.

AI Gateway runs inside Basecamp or headless under `logosctl`. A node should be always on, so in
practice that means `logosctl` on the machine that serves the model.

## 2. routstr-core

Follow routstr-core's [provider quickstart](https://github.com/Routstr/routstr-core/blob/main/docs/provider/quickstart.md)
(Docker Compose; the standard stack includes a Tor onion service). Then, in its dashboard or CLI:

- **Add a provider** of the generic OpenAI-compatible type: base URL = AI Gateway's local endpoint
  (`http://127.0.0.1:<port>/v1`, reachable from the container), API key = the endpoint token.
- **Prices:** a local model has no upstream price, so set a per-model price
  ([pricing](https://github.com/Routstr/routstr-core/blob/main/docs/provider/pricing.md)). Compare with
  similar models on [routstr.com](https://routstr.com) to land on a reasonable price.
- **Mints:** accept the mints most clients pay from (each node lists its mints in `/v1/info`).
- **Expose only the models you mean to sell.** The endpoint lists every model AI Gateway reaches.

## 3. Provider credits (Venice)

- Create a **separate** Venice API key for the node, with an epoch (daily) DIEM consumption limit
  and USD spending off. When the cap is reached, Venice refuses with
  `402 API_KEY_DIEM_SPEND_LIMIT_EXCEEDED` and nothing more is spent. Your own key is unaffected.
- Add it in routstr-core as a provider (directly, or through an AI Gateway Venice connector to
  share the slot limit).
- **Read Venice's terms first.** Section 7.3 allows powering a service for third parties, but you
  must bind your users to terms at least as protective as Venice's, you stay liable for what they
  do, and Venice may revoke keys at any time. Routstr users are anonymous, so that liability is
  yours to weigh.
- Known gap: once the daily cap is hit, the node keeps listing Venice models and answers 402 until
  the cap resets. A fix belongs in routstr-core (ADR 0002).

## 4. Check it

- `curl --socks5-hostname 127.0.0.1:9050 http://<onion>/v1/info` lists your mints and models.
- AI Gateway with the Routstr connector, pointed at your node in `config.json`
  (`"node": "http://<onion>"`), pays for and gets an answer. Run three at once to see the slot
  limit turn one away.
- The node appears in routstrd's provider list after its Nostr announcement.
