# Kora Configuration Reference (kora.toml)

Complete reference for all kora.toml sections and fields.

## Table of Contents

- [Core Settings](#core-settings)
- [Authentication](#authentication)
- [Caching](#caching)
- [Solana RPC Failover](#solana-rpc-failover)
- [Usage Limits](#usage-limits)
- [Enabled Methods](#enabled-methods)
- [Bundle Configuration](#bundle-configuration)
- [Lighthouse Protection](#lighthouse-protection)
- [Validation](#validation)
- [Token-2022 Extensions](#token-2022-extensions)
- [Fee Payer Policy](#fee-payer-policy)
- [Pricing](#pricing)
- [Metrics](#metrics)
- [Production Example](#production-example)

---

## Core Settings

```toml
[kora]
rate_limit = 100           # Requests per second
payment_address = "<pubkey>"  # Optional: payment destination (defaults to signer address)
```

`payment_address`: If set, fee payments go to this address instead of the signer. Useful for separating signing keys from payment collection.

---

## Authentication

```toml
[kora.auth]
api_key = "your-api-key"           # or set KORA_API_KEY env var
hmac_secret = "your-hmac-secret"   # or set KORA_HMAC_SECRET env var
max_timestamp_age = 300            # HMAC timestamp validity in seconds (default: 300)
recaptcha_secret = "your-secret"   # or set KORA_RECAPTCHA_SECRET env var
recaptcha_score_threshold = 0.5    # Minimum score to pass (default: 0.5, range: 0.0-1.0)
protected_methods = [              # Methods requiring reCAPTCHA (default: signing methods)
    "sign_transaction",
    "sign_and_send_transaction",
    "sign_bundle",
    "sign_and_send_bundle",
]
```

All three methods optional. Can use simultaneously. `/liveness` always exempt.

**API Key**: Client sends `x-api-key` header.

**HMAC**: Client sends `x-timestamp` + `x-hmac-signature` (SHA256 of `timestamp + body`).

**reCAPTCHA v3**: Bot protection. Client sends `x-recaptcha-token` header. Server verifies score against threshold. Only checked on `protected_methods` (signing methods by default).

**Best practices**: 32+ char keys, regular rotation, HTTPS in production.

---

## Caching

```toml
[kora.cache]
enabled = false                    # Enable Redis caching
url = "redis://localhost:6379"     # Redis connection URL
default_ttl = 300                  # Default TTL in seconds
account_ttl = 60                   # Token account cache TTL
```

Caches token account lookups. Optional but recommended for high-throughput production.

---

## Solana RPC Failover

`--rpc-url` (env `RPC_URL`) accepts a comma-separated list of endpoints, tried in order. The first
is the primary. A single URL behaves as before. URLs that contain a comma are not supported in the
list. Exact duplicates are dropped. `kora rpc start`, `initialize-atas` and `validate-with-rpc`
refuse to start if an entry is not an http or https URL. Keep URLs out of `kora.toml`: they usually
carry API keys.

```bash
RPC_URL="https://primary.example.com/?api-key=...,https://backup.example.com/<token>"
WSS_URL="wss://primary.example.com/?api-key=...,wss://backup.example.com/<token>"
```

`--wss-url` (env `WSS_URL`) is optional and accepts a comma-separated list of `ws://` or `wss://`
endpoints aligned by position with `RPC_URL` (no embedded `user:pass@` userinfo). When set, Kora
uses `signatureSubscribe` on whichever endpoint `FailoverSender` considers active to confirm
`signAndSendTransaction` (`respond_after = "confirmed"`) directly from WebSocket notifications,
avoiding 500ms HTTPS polling while subscribed (a 2s HTTPS safety-net check still runs for expired
blockhashes or silently dropped notifications). Empty slots (e.g. `wss://primary,,wss://backup2`),
omitted trailing entries, or WSS outages fall back to 500ms HTTPS polling without tripping HTTP
failover breakers.

```toml
[kora.rpc_failover]
attempt_timeout_seconds = 10   # One attempt against one endpoint (default: 10, min 1)
request_timeout_seconds = 90   # Across all endpoints (default: 90, >= attempt_timeout_seconds)
failure_threshold = 3          # Consecutive endpoint faults that open a breaker (default: 3, min 1)
cooldown_seconds = 30          # Wait before an open breaker lets one probe through (default: 30)
```

Each call goes to the first endpoint whose breaker is closed, or whose cooldown has passed (one
probe request at a time). It moves to the next endpoint on an endpoint fault and returns at once on
a request fault:

| Endpoint fault (try next endpoint) | Request fault (returned as is) |
|---|---|
| Connect or transport error, attempt timeout | Preflight or simulation failure |
| HTTP 5xx, 401, 402, 403, 404, 408 and 429 | Other HTTP 4xx (breaker untouched) |
| 200 with a body that is not a JSON-RPC response | Invalid params |
| JSON-RPC errors -32603 and -32005 | Any other JSON-RPC error |

A 429 moves to the next endpoint at once. When no other endpoint is left for the call (a single
URL, or the others already failed), the same endpoint is retried up to 5 times, waiting 500ms or
`Retry-After` (under 120s), within `request_timeout_seconds`.

A request fault counts as a success for the breaker. When every breaker is open the endpoints are
still tried in order, so a single endpoint never rejects calls on its own. If all endpoints fail,
the last endpoint fault is returned. Resending a signed transaction to the next endpoint is safe: a
signature cannot execute twice. If the next endpoint answers "already processed" after a resend,
the call returns the transaction signature as a success.

Logs and metrics name endpoints by index (0 is the primary) and scheme, host and port, never the
full URL. See `kora_rpc_failovers_total` and `kora_rpc_endpoint_circuit_open` under Metrics.

---

## Usage Limits

Rule-based per-user limiting with Redis backend.

```toml
[kora.usage_limit]
enabled = false                          # Enable per-user limits
cache_url = "redis://redis:6379"         # Requires Redis
fallback_if_unavailable = false          # Allow transactions if Redis is down

# Transaction-level limit
[[kora.usage_limit.rules]]
type = "transaction"
max = 100
window_seconds = 3600                    # 100 transactions per hour

# Instruction-level limit (specific program + instruction)
[[kora.usage_limit.rules]]
type = "instruction"
program = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"
instruction = "CreateIdempotent"
max = 10
window_seconds = 3600                    # 10 Kora-funded ATA creations per hour
```

**Rule types**:
- `transaction`: Limits total transactions per user within the time window
- `instruction`: Limits specific program instruction usage per user within the time window. Only instructions Kora funds are countable: System `CreateAccount`/`CreateAccountWithSeed`, ATA `Create`/`CreateIdempotent`, and Loader-v4 and BPF Loader Upgradeable instructions where Kora is the authority or payer. Any other program/instruction pair is rejected at startup.

Requires `user_id` parameter in signing requests when enabled with `free` pricing.

> **Security:** `user_id` is trusted app-supplied input — Kora keys quota by it directly and does not verify it. Require authentication (API key or HMAC) before exposing usage-limited signing to untrusted callers; otherwise a caller can rotate `user_id` to reset its own quota. In paid pricing, requests that omit `user_id` are keyed to the payment source-account owner.

---

## Enabled Methods

```toml
[kora.enabled_methods]
liveness = true
get_version = true
estimate_transaction_fee = true
estimate_bundle_fee = true
get_supported_tokens = true
sign_transaction = true
sign_and_send_transaction = true
sign_bundle = true
sign_and_send_bundle = true
get_blockhash = true
get_config = true
get_payer_signer = true
```

The section is optional. Methods that are omitted take their default: `true`, except `estimate_bundle_fee`, `sign_bundle`, and `sign_and_send_bundle`, which default to `false` (bundle methods are opt-in).

---

## Bundle Configuration

Enable atomic multi-transaction execution via Jito block engine.

```toml
[kora.bundle]
enabled = true

[kora.bundle.jito]
block_engine_url = "https://mainnet.block-engine.jito.wtf"
```

When Jito tips are paid by Kora, set `allow_transfer = true` in `[validation.fee_payer_policy.system]`.

Enables bundle support. Max 5 transactions per bundle. The `sign_bundle`, `sign_and_send_bundle`, and `estimate_bundle_fee` methods must also be enabled in `[kora.enabled_methods]`, where they default to `false`.

---

## Lighthouse Protection

Adds balance assertion instructions to protect the fee payer from drainage attacks.

```toml
[kora.lighthouse]
enabled = true
fail_if_transaction_size_overflow = true   # Fail if assertion doesn't fit in transaction
```

Only applies to `signTransaction`/`signBundle` (not broadcast methods). Requires Lighthouse program in `allowed_programs`:

```
L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95
```

When enabled, the returned transaction message may be modified (balance assertion added), invalidating client signatures. Client must re-sign after receiving the modified transaction.

---

## Validation

```toml
[validation]
max_allowed_lamports = 1000000     # Max transaction value in lamports
# max_priority_fee_lamports = 100000 # Max priority fee in lamports (unset = unlimited, 0 = none).
                                     # Covers ComputeBudget instructions and the v1 transaction config.
max_signatures = 10                # Max signatures per transaction
price_source = "Mock"              # "Mock", "Jupiter", "CoinGecko" or "Custom"
allow_durable_transactions = false # Allow durable nonce transactions (security risk!)
# allowed_transaction_versions = ["legacy", 0, 1] # Accepted transaction versions (default: all)

# Program allowlist (by public key)
allowed_programs = [
    "11111111111111111111111111111111",              # System Program
    "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",  # Token Program
    "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL", # Associated Token Program
    "AddressLookupTab1e1111111111111111111111111",    # Address Lookup Table
    "ComputeBudget111111111111111111111111111111",     # Compute Budget
    "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr",  # Memo Program
]

# Programs that may run only while no instruction for them, top-level or CPI, includes the
# fee payer. Transfers inside them never count as payment. Ignored when allowed_programs = "All".
sponsor_only_programs = []         # or "All"

# Token allowlists (by mint address)
allowed_tokens = ["<usdc-mint>"]
allowed_spl_paid_tokens = ["<usdc-mint>"]

# Blocked accounts
disallowed_accounts = []

# Programs a transaction must call (at least one)
# require_one_of_programs = []
```

**`price_source`**:
- `"Mock"`: Fixed 1:1 price ratio (testing/development)
- `"Jupiter"`: Live Jupiter API prices (production). Requires `JUPITER_API_KEY` env var.
- `"CoinGecko"`: Live CoinGecko prices. Requires `COINGECKO_API_KEY` (Pro plan) or `COINGECKO_DEMO_API_KEY` (Demo plan); Pro wins when both are set.
- `"Custom"`: Any HTTP API that returns USD prices, described in `[validation.custom_price_source]`.

**Price freshness**: two optional checks, both `0` (off) by default.

- `max_price_staleness_slots`: rejects a price whose slot is more than this many slots behind the current slot. Only Jupiter prices carry a slot, so CoinGecko and Custom require `0`.
- `max_price_age_secs`: rejects a price whose source last updated it more than this many seconds ago. CoinGecko supplies the update time, and Custom does when `updated_at_pointer` is set. Jupiter, Mock and Custom without `updated_at_pointer` require `0`. A token's age is the older of its own update time and SOL's. The time is when the source last updated the price, not when Kora fetched it, so set the limit above the source's update interval, or every request is rejected.

**`[validation.custom_price_source]`** (place it after all `[validation]` keys). This example is the CoinGecko Demo API expressed as a custom source:

```toml
[validation.custom_price_source]
url = "https://api.coingecko.com/api/v3/simple/token_price/solana?contract_addresses={mints}&vs_currencies=usd&include_last_updated_at=true"
price_pointer = "/{mint}/usd"         # RFC 6901 JSON pointer to the USD price
updated_at_pointer = "/{mint}/last_updated_at" # optional, JSON pointer to the update time
api_key_header = "x-cg-demo-api-key"  # optional, set together with api_key_env
api_key_env = "COINGECKO_DEMO_API_KEY" # name of the env var holding the key, not the key
```

- `url` contains exactly one of `{mints}` (one request with SOL and every mint, comma-separated) or `{mint}` (one request per mint). `url` must use https. Plain http is accepted only for a loopback host (`localhost`, `127.0.0.0/8`, `::1`), such as a local sidecar proxy.
- `price_pointer` must start with `/` and contain `{mint}`. The value may be a JSON number or a numeric string.
- `updated_at_pointer` follows the same rules. Its value must be an integer number of unix seconds, as a JSON number or a string, and a request fails when it is missing. Values more than 60 seconds in the future (such as Unix milliseconds) are rejected when `max_price_age_secs` is non-zero.
- The table is not returned by `getConfig`, so a key in the URL query string stays private. Prefer `api_key_env` anyway.

**`allow_durable_transactions`**: Allows nonce-based transactions. Security risk: transactions can be replayed after nonce advance.

**`allowed_transaction_versions`**: Transaction message versions the node accepts, `"legacy"` (a string), `0` and `1` (integers). Defaults to all three. Transactions of any other version fail transaction validation on the signing, sending and bundle methods. Bundle transactions left out of `sign_only_indices` are not validated, so their version is not checked either. An empty list, or a number other than 0 or 1, fails config validation.

---

## Token-2022 Extensions

```toml
[validation.token2022]
blocked_mint_extensions = [
    "transfer_hook",
    "pausable",
    "permanent_delegate",    # Security risk: can transfer/burn any tokens
    "confidential_transfer",
    "group_pointer",
    "member_pointer",
]
blocked_account_extensions = [
    "cpi_guard",
    "memo_transfer",
]
```

Block specific Token-2022 extensions from being used in transactions.

---

## Fee Payer Policy

Controls what actions the fee payer signer can perform. Every flag defaults to `false`, so an
omitted section denies everything in it. Enable only what your flows need.

Sections, each named after the program it gates:

```toml
[validation.fee_payer_policy.system]                  # transfer, assign, create_account, allocate
[validation.fee_payer_policy.system.nonce]            # initialize, advance, authorize, withdraw
[validation.fee_payer_policy.spl_token]
[validation.fee_payer_policy.token_2022]              # spl_token's flags plus extension-authority and reallocate
[validation.fee_payer_policy.alt]                     # create, extend, freeze, deactivate, close
[validation.fee_payer_policy.bpf_loader_upgradeable]
[validation.fee_payer_policy.loader_v4]
```

Every flag is named `allow_<instruction>` in snake_case. The token and loader sections carry more
than a dozen flags each and gain new ones as instructions are gated, so read the policy structs in
`crates/lib/src/config.rs` for the current list instead of copying a table. `kora config validate`
rejects unknown keys, which makes it a reliable check on a hand-written policy.

A couple of guards are deliberately *not* flag-gated and always apply: BPF Loader Upgradeable
`Close` with a foreign recipient, and Loader v4 `SetProgramLength` with a recipient other than the
fee payer.

Some gated instructions fund rent through a System Transfer CPI from the fee payer, and simulation surfaces that CPI to the `system` section too. Token-2022 `Reallocate` with the fee payer as `payer` and ALT `ExtendLookupTable` both need `system.allow_transfer = true` on top of their own flag, and the rent counts toward `max_allowed_lamports`.

**Security note**: defaulting to `false` means the policy is safe when under-specified, and each
`true` is an explicit acceptance of that drain vector. Under `fixed`/`free` pricing the node does
not price its own SOL outflow, so transfer flags in particular must stay `false`.

### Sponsoring rent for one program

`allow_create_account = true` lets any request make the fee payer fund any account creation.
`require_one_of_programs` keeps the fee payer from paying fees for transactions that never call
your program; the `create_account_only_via` plugin keeps it from funding accounts your program
did not ask for. A relay for one program needs both:

```toml
[validation]
allowed_programs = ["<MY_PROGRAM_ID>", "11111111111111111111111111111111", "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"]
require_one_of_programs = ["<MY_PROGRAM_ID>"]

[validation.fee_payer_policy.system]
allow_create_account = true

[kora.plugins]
enabled = ["create_account_only_via"]

[kora.plugins.create_account_only_via]
programs = ["<MY_PROGRAM_ID>"]
```

With the plugin enabled, a System `CreateAccount`, `CreateAccountWithSeed` or `CreateAccountAllowPrefund`
and an Associated Token Account `Create` or `CreateIdempotent` whose payer is the fee payer is
accepted only when simulation shows that a listed program made the CPI directly. A top-level one is
rejected, and so is one whose direct caller simulation does not show. The System call that the
Associated Token Account program makes for a create is judged by the program that called the Associated
Token Account program. Creations funded by someone else are not affected.

Do not list a program that calls arbitrary programs, such as a forwarder, a router or an "execute"
instruction. Such a program can make a creation directly on behalf of any caller, and the plugin
accepts it because the listed program made the call.
The plugin runs on the signing methods. Each listed program must also be in `allowed_programs`;
`kora config validate` fails when one is not, when the list is empty, or when the list is set
without enabling the plugin, and warns while `allow_create_account = false` or `allow_transfer = true`. The listed programs decide which
accounts the fee payer funds, bounded per request by `max_allowed_lamports`.

The guarantee needs `allow_transfer = false`. With transfers allowed, a top-level fee payer
`Transfer` followed by `Allocate` and `Assign` creates an account the plugin does not see.

### Sponsoring Starkraft key registration

The `starkraft` plugin lets the fee payer pay for free post-quantum key registration in
[Starkraft](https://github.com/blueshift-gg/starkraft) (a STARK verifier and a registry, devnet
only). `examples/starkraft/` is a working setup.

```toml
[validation]
allowed_programs = [
    "11111111111111111111111111111111",
    "ComputeBudget111111111111111111111111111111",
    "CRo58HKbghnHac1v1wdTLkC5sEYgw6mzcTF1bGfbTkc5",  # Starkraft verifier
    "89fZb7X3Aeh6Wrafw21iPsUCxvrfcTz5yK3Qu4gwSZe8",  # Starkraft registry
]
max_allowed_lamports = 55000000  # session rent plus margin
max_priority_fee_lamports = 100000

[validation.price]
type = "free"

[validation.fee_payer_policy.system]
allow_create_account = true  # the session account
allow_transfer = true        # Register pays the registry entry rent through a System CPI

[kora.plugins]
enabled = ["starkraft"]

[kora.plugins.starkraft]
max_session_slots = 9000   # latest a session may expire, in slots after the current one
allow_buffered = false     # buffered sessions hold the whole proof and cost more rent
# verifier_program and registry_program default to the devnet IDs above
```

With the plugin enabled, every top-level instruction must be a ComputeBudget instruction, a System
`CreateAccount` owned by the verifier, a verifier instruction or a registry `Register`. A plain fee
payer `Transfer` is rejected, so `allow_transfer = true` is safe only with the plugin on. The plugin
also rejects a transaction when:

- a verifier account is created without an `Initialize` in the same transaction;
- the session authority (the rent refund address) is not the fee payer;
- the session expires more than `max_session_slots` after the current slot;
- it uses a buffered session while `allow_buffered = false`;
- a `Consume` has no `Register` of the same session in the same transaction;
- a `Close` sends the rent to anyone but the fee payer;
- a CPI is anything but a System call made by the registry.

Payment instructions are rejected, so use `free` pricing, and add `[kora.usage_limit]` rules with
auth that binds `user_id`. Without them one client can lock fee payer SOL in any number of sessions.
Nothing in Kora closes expired sessions: run a sweeper that sends `Close` to recover their rent.
`kora config validate` fails when the program IDs are invalid, equal or missing from
`allowed_programs`, or when `[kora.plugins.starkraft]` is set without enabling the plugin, and warns
about missing usage limits, policy flags, a missing priority fee cap and non-free pricing.

### Sponsoring PQ Key Registry signups

The `pq_key_registry` plugin lets the fee payer pay the account deposit for free post-quantum key
registration in the [PQ Key Registry](https://github.com/solana-program/pq-key-registry). The
program has no deployment yet, so `program_id` has no default. `examples/pq-key-registry/` is a
working setup on a local validator.

```toml
[validation]
allowed_programs = [
    "11111111111111111111111111111111",
    "<registry program id>",
]
max_allowed_lamports = 1700000  # registry rent plus fees
max_priority_fee_lamports = 0

[validation.price]
type = "free"

[validation.fee_payer_policy.system]
allow_transfer = true  # the deposit into the wallet's registry account

[kora.plugins]
enabled = ["pq_key_registry"]

[kora.plugins.pq_key_registry]
program_id = "<registry program id>"  # required, no default
```

With the plugin enabled, a transaction must hold exactly one registry `Create`, and may hold one fee
payer System `Transfer` placed before it. ComputeBudget, `Update`, `Close` and every other
instruction are rejected, so `allow_transfer = true` is safe only with the plugin on. The plugin also
rejects a transaction when:

- the `Create` data or accounts are malformed, or its registry account is not the
  `[b"registry", wallet]` PDA of the wallet;
- the `Transfer` goes anywhere but that registry account, or moves more than the registry's
  rent-exempt minimum, read from the cluster;
- the signers are not exactly the fee payer and the wallet, or the wallet is the fee payer.

The deposit never comes back to Kora: the wallet can `Close` its registry account and send the
lamports anywhere. Use `free` pricing, and add `[kora.usage_limit]` rules with auth that binds
`user_id`, or one client can collect deposits with fresh wallets. `kora config validate` fails when
`program_id` is missing, invalid or the System program, when the registry or System program is
missing from `allowed_programs`, or when `[kora.plugins.pq_key_registry]` is set without enabling the
plugin, and warns about missing usage limits, `allow_transfer = false`, a missing priority fee cap
and non-free pricing.

---

## Pricing

Three models:

### Margin (default, recommended)

```toml
[validation.price]
type = "margin"
margin = 0.1    # 10% markup on calculated fees
```

Includes fee payer outflow in calculation. Safest option.

### Fixed

```toml
[validation.price]
type = "fixed"
amount = 1000       # Fixed amount in token's smallest unit
token = "<mint>"    # Token mint for the fixed price
strict = false      # If true, rejects transactions where actual cost exceeds fixed amount
```

Does NOT include fee payer outflow. Must secure fee payer policy.

### Free

```toml
[validation.price]
type = "free"
```

No charge. Does NOT include fee payer outflow. Must secure fee payer policy.

---

## Metrics

```toml
[metrics]
enabled = true
endpoint = "/metrics"   # HTTP path for metrics endpoint
port = 9090

[metrics.fee_payer_balance]
enabled = true
expiry_seconds = 60
```

Exposes Prometheus `/metrics` endpoint with:
- `kora_http_requests_total{method, status}` - Request count
- `kora_http_request_duration_seconds` - Response time percentiles
- `signer_balance_lamports{signer_name, signer_pubkey}` - SOL balance per signer
- `signer_balance_fetch_errors_total{signer_name, signer_pubkey}` - Failed balance fetches. On failure `signer_balance_lamports` keeps its last value instead of dropping to 0, so alert on this counter for "balance unknown"
- `kora_rpc_failovers_total{endpoint}` - Calls that moved to the next Solana RPC endpoint after
  the endpoint at this index failed
- `kora_rpc_endpoint_circuit_open{endpoint}` - 1 while the breaker of the endpoint at this index is
  open or half-open

Use with Prometheus + Grafana. Run `just run-metrics` for local setup.

**Security**: Metrics endpoint is public by default. Consider firewall or auth in production.

---

## Production Example

```toml
[kora]
rate_limit = 500
payment_address = "<payment-collection-pubkey>"

[kora.auth]
api_key = "prod-api-key-32chars-minimum-here"
hmac_secret = "prod-hmac-secret-32chars-minimum"
recaptcha_secret = "your-recaptcha-v3-secret"
recaptcha_score_threshold = 0.5

[kora.cache]
enabled = true
url = "redis://redis:6379"
default_ttl = 300
account_ttl = 60

[kora.usage_limit]
enabled = true
cache_url = "redis://redis:6379"
fallback_if_unavailable = false

[[kora.usage_limit.rules]]
type = "transaction"
max = 100
window_seconds = 3600

[[kora.usage_limit.rules]]
type = "instruction"
program = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"
instruction = "CreateIdempotent"
max = 50
window_seconds = 3600

[kora.bundle]
enabled = true

[kora.bundle.jito]
block_engine_url = "https://mainnet.block-engine.jito.wtf"

[kora.lighthouse]
enabled = true
fail_if_transaction_size_overflow = true

[validation]
max_allowed_lamports = 5000000
max_signatures = 10
price_source = "Jupiter"
allow_durable_transactions = false

allowed_programs = [
    "11111111111111111111111111111111",
    "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
    "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL",
    "ComputeBudget111111111111111111111111111111",
    "L2TExMFKdjpN9kozasaurPirfHy9P8sbXoAN1qA3S95",
]

allowed_tokens = ["EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"]
allowed_spl_paid_tokens = ["EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"]
disallowed_accounts = []

[validation.price]
type = "margin"
margin = 0.05

[validation.fee_payer_policy.system]
allow_transfer = true              # Required for Jito tips
allow_assign = false
allow_create_account = false
allow_allocate = false

[validation.fee_payer_policy.system.nonce]
allow_initialize = false
allow_advance = false
allow_authorize = false
allow_withdraw = false

[validation.fee_payer_policy.spl_token]
allow_transfer = false
allow_burn = false
allow_close_account = false
allow_approve = false
allow_revoke = false
allow_set_authority = false
allow_mint_to = false
allow_initialize_mint = false
allow_initialize_account = false
allow_initialize_multisig = false
allow_freeze_account = false
allow_thaw_account = false

[validation.fee_payer_policy.token_2022]
allow_transfer = false
allow_burn = false
allow_close_account = false
allow_approve = false
allow_revoke = false
allow_set_authority = false
allow_mint_to = false
allow_initialize_mint = false
allow_initialize_account = false
allow_initialize_multisig = false
allow_freeze_account = false
allow_thaw_account = false

[validation.token2022]
blocked_mint_extensions = ["permanent_delegate", "transfer_hook"]
blocked_account_extensions = []

[metrics]
enabled = true
endpoint = "/metrics"
port = 9090

[metrics.fee_payer_balance]
enabled = true
expiry_seconds = 30
```
