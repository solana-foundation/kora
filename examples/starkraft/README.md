# Free post-quantum key registration with Starkraft and Kora

A Kora node pays every fee and all rent so a user can record, for free, which post-quantum key their Solana (Ed25519) key migrates to in the [Starkraft](https://github.com/blueshift-gg/starkraft) registry on devnet. The registration is authorized by a zero-knowledge proof, not by an Ed25519 signature.

This example has two halves:

- **The node**, for operators: `kora.toml` and `signers.toml` configure a Kora node that sponsors Starkraft registrations and nothing else. See [Run the node](#run-the-node).
- **The client**, for trying the node: `client/` stands in for a user's wallet or app. It creates a throwaway Ed25519 key and ML-DSA-44 key, proves the Ed25519 key, streams the proof into the Starkraft verifier through Kora's `signAndSendTransaction`, then registers the migration and gives the session rent back to Kora. See [Try it with the client](#try-it-with-the-client).

Kora only signs as fee payer. The user's keys and the proving stay on the user's side, and Kora never sees a secret.

### What Starkraft proves

A Starkraft key proof (config 33) is a STARK showing knowledge of the 32-byte seed behind an Ed25519 public key. The seed, its SHA-512 digest and the signing scalar stay private. The proof binds a 32-byte context, and for migrations that context commits to the registry, the old key and the post-quantum key's hash, so the proof cannot be redirected.

The proof uses only hashes (SHA-256 Merkle trees, FRI), with no discrete logarithms. A quantum computer that can forge Ed25519 signatures cannot forge this proof, so a registry entry stays trustworthy after Ed25519 breaks. The registry accepts exactly one entry per old key, and that entry is final.

### Cost per registration

| item | value | source |
|---|---|---|
| proof | ~109 KB (108,328 to 109,480 bytes in 3 runs) | Starkraft BENCHMARKS: 107.5 to 110.2 KB |
| proving | 1.0 to 5.1 s on 16 cores in 3 runs | measured with `--prove-only`; Starkraft: 5 to 15 s and ~0.8 GB |
| transactions | 30 to 31 V1 transactions: 1 create, 28 to 29 verify, 1 register+consume+close | measured with `--prove-only` |
| compute | ~2.63M CU in total, up to ~822k CU per transaction | Starkraft BENCHMARKS |
| fees | 31 to 32 signatures at 5,000 lamports each, about 0.00016 SOL, with no priority fee | |
| session rent (19,052 bytes) | 0.0494 SOL on devnet today, 0.1335 SOL at 6,960 lamports/byte | `getMinimumBalanceForRentExemption`; Starkraft README |
| registry entry rent (120 bytes) | 0.00064 SOL on devnet today, 0.0017 SOL at 6,960 lamports/byte | same |

Kora gets the session rent back in the last transaction. The fees and the entry rent are spent for good: about 0.0008 SOL per registration on devnet.

## Run the node

### What the Kora node enforces

The `starkraft` plugin (`[kora.plugins] enabled = ["starkraft"]`) admits only the session flow. It rejects a transaction when:

- a top-level instruction is anything other than a System `CreateAccount` owned by the verifier, a verifier instruction, a registry `Register` or a ComputeBudget instruction. A plain transfer from the fee payer is rejected;
- a verifier account is created without an `Initialize` in the same transaction;
- the session authority is not Kora's fee payer. The authority is where the rent goes back, and the only key that may `Consume`;
- the session expires more than `max_session_slots` (9,000 slots, about an hour) after the current slot;
- it creates or writes a buffered session, because `allow_buffered = false`;
- a `Consume` has no `Register` of the same session in the same transaction, so nobody can have Kora consume and close someone else's verified session;
- a `Close` sends the rent to anyone but the fee payer;
- it makes a CPI other than the System calls the registry makes to pay for the entry.

Kora's own checks add these limits: only the four programs are allowed, only V1 transactions, at most 2 signatures, no priority fee (`max_priority_fee_lamports = 0`), and at most 0.055 SOL out of the fee payer per transaction (session rent plus margin). Raise `max_allowed_lamports` to about 0.14 SOL on a cluster that charges 6,960 lamports per byte.

`allow_transfer` and `allow_create_account` are on only because the plugin narrows them to the session account and the registry entry rent. Without the plugin they let any caller move up to `max_allowed_lamports` out of the fee payer per transaction, so do not copy them into a node that does not run it.

### Why the usage limits are required

A fresh Ed25519 key costs nothing, and a proof costs a few seconds of CPU. Without limits, one client can make Kora pay for any number of registrations and lock Kora's SOL in every session it abandons: `max_allowed_lamports` caps what the fee payer funds per transaction, so each abandoned session holds up to 0.055 SOL (this client funds exactly the 0.0494 SOL devnet rent) until it expires and someone closes it.

`kora.toml` allows each `user_id` at most 3 session creations (System `CreateAccount` funded by Kora) and 100 Kora-signed transactions per day. That covers three registrations with retries. The counts live in Kora's memory and reset when it restarts; set `cache_url` (Redis) under `[kora.usage_limit]` to keep them.

These limits are not per user in this example. With free pricing, Kora takes `user_id` from the request as given. The client here calls Kora directly, so a caller can pick a new `user_id` and get a new quota; `kora config validate` warns about exactly this. To make the limit hold per user, put an app backend in front of Kora: it authenticates the user, sets `user_id` to that user's id, and calls Kora with an API key or HMAC (`[kora.auth]`) that clients never see.

### Residual risks

- **Racing chunks.** `Verify` is permissionless. Anyone can land a committed chunk before Kora's transaction does, so Kora's transaction fails on-chain and Kora still pays its fee. The client re-reads the session and continues from there.
- **Abandoned sessions.** A client can create a session and stop. Its rent stays locked until the session expires and someone sends `Close`, and nothing in Kora does that. Run a sweeper, for example `starkraft close --session <SESSION> --rpc devnet --program-id CRo58HKbghnHac1v1wdTLkC5sEYgw6mzcTF1bGfbTkc5`.
- **Upgrade authority.** Both devnet programs are upgradeable (authority `21VbD6sGvLyuvkwLZMTXnuYJmPiAWUBDkdeH68q2sPyT`). Whoever holds it can forge verified sessions or registry entries.
- **The registry records intent only.** SOL and tokens stay under Ed25519 control until a runtime rule or wallet program enforces the registry.
- **Devnet only, not audited.** Starkraft is experimental and not externally audited, and neither is the plugin.

### Start it

You need a devnet fee payer with about 0.06 SOL, and a Kora build that includes the `starkraft` plugin.

```bash
cargo build --release -p kora-cli

export KORA_PRIVATE_KEY="$(cat /path/to/devnet-fee-payer.json)"
cd examples/starkraft
../../target/release/kora --config kora.toml --rpc-url https://api.devnet.solana.com \
  rpc start --signers-config signers.toml
```

## Try it with the client

The client plays the user: it makes fresh keys for each run and keeps none of them. A real wallet would prove the user's existing Ed25519 key and store the new post-quantum key itself.

With the node running, in another shell:

```bash
cd examples/starkraft/client
cargo run --release                    # register through Kora on devnet
cargo run --release -- --prove-only    # prove, verify and build every transaction offline
```

Environment variables: `KORA_URL` (default `http://127.0.0.1:8080`), `RPC_URL` (default `https://api.devnet.solana.com`) and `KORA_USER_ID` (default `demo-user`). `--ttl-slots` sets the session lifetime (default 4,500). The ML-DSA-44 key comes from the pure-Rust [`fips204`](https://crates.io/crates/fips204) crate. Its 1,312-byte raw public key is the FIPS 204 encoding that the registry hashes.

`--write-plugin-fixture <path>` builds a create and a finish transaction offline and writes them as JSON. The Kora plugin tests run these transactions from `crates/lib/src/tests/starkraft_fixture.json`, so they catch a plugin that misreads what Starkraft builds. Regenerate that file with this flag when the pinned Starkraft commit changes.

The client depends on Starkraft by git, pinned to commit `447769e3bcf8faa72374bd6f17f6032a1df48454`, and targets the devnet verifier `CRo58HKbghnHac1v1wdTLkC5sEYgw6mzcTF1bGfbTkc5` and registry `89fZb7X3Aeh6Wrafw21iPsUCxvrfcTz5yK3Qu4gwSZe8`.

Sample `--prove-only` output:

```text
old key:     CukyujEdHbZ8pjg2eD2yAFMqa9ydxWWNVvVf7qvLGEpg
pq key:      ml-dsa-44 c79979b84cb1103ae80d39d2756d6b3df8274c554f223330109c2092a4ceac9b
context:     650262f0300d19fc5d4ab6db09a79f273db767d1af3e9327bbd76f8fc5c32556
proof:       109480 bytes, config 33, proved in 3.4s
local check: VALID in 361.7µs
plan:        31 V1 transactions (1 create, 29 verify, 1 register+consume+close), largest 4094 bytes
session:     19052 bytes
```
