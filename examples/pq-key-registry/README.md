# Free post-quantum key registration with the PQ Key Registry and Kora

A Kora node pays the fee and the account deposit so a wallet can register, for free, the post-quantum (PQ) keys it will use if Ed25519 is ever broken. The registry is the [PQ Key Registry](https://github.com/solana-program/pq-key-registry) program, which has no deployment yet, so this example runs it on a local validator.

This example has two halves:

- **The node**, for operators: `kora.toml` and `signers.toml` configure a Kora node that sponsors PQ Key Registry `Create` and nothing else. See [Run the node](#run-the-node).
- **The client**, for trying the node: `client/` stands in for a user's wallet. It creates an Ed25519 wallet (or loads yours), derives its PQ keys and their Merkle root, and sends one transaction through Kora's `signAndSendTransaction`: a System transfer of the deposit from Kora's fee payer into the wallet's registry account, then the registry's `Create`. It then reads the account back and checks that it holds the root. See [Try it with the client](#try-it-with-the-client).

Kora only signs as fee payer. The wallet's keys stay on the user's side, and Kora never sees a secret.

### What the registry protects, and what it does not

The wallet derives one ML-DSA-44, one FN-DSA-R3-512 and one SLH-DSA-SHA2-128s key from its own Ed25519 seed, so its existing backup covers them. It commits to their public keys in a Merkle root and registers that root in an account at `[b"registry", wallet]`, with an update lock that only the wallet seed can open.

If Ed25519 falls, the plan is to halt the cluster, restore registry state from a snapshot taken before the first forgery, and patch validators to accept a PQ signature from any key in a wallet's registered root in place of its Ed25519 signature. A forged Ed25519 signature cannot open the update lock, so a wallet that registered before the attack keeps its root.

Nothing verifies a PQ signature on chain today. The registry only records the commitment; until that halt and patch happen, SOL and tokens stay under Ed25519 control alone. A wallet that never registered has no protection: after a break, an attacker can register their own root for it.

### Cost per registration

| item | lamports | note |
|---|---|---|
| deposit (114-byte account) | 1,684,320 | rent-exempt minimum at 6,960 lamports per byte; the client reads it from the cluster |
| fee | 10,000 | two signatures (Kora and the wallet), no priority fee |
| Kora spends | 1,694,320 | measured on the local validator |

The deposit does not come back to Kora. `Close` deletes the registry account and sends the deposit to any address the wallet names, so it belongs to the user from the moment the account exists. Kora spends about 0.0017 SOL per registration for good.

## Run the node

### What the Kora node enforces

The `pq_key_registry` plugin (`[kora.plugins] enabled = ["pq_key_registry"]`, with the registry's `program_id`) narrows `allow_transfer`: a transaction may hold exactly one registry `Create` and at most one System transfer from Kora's fee payer, placed before it, into the registry account of the wallet that signs the `Create`, for at most the rent-exempt minimum. The signers must be exactly Kora's fee payer and that wallet. A larger transfer, a second transfer, a transfer to another account, a registry `Update` or `Close`, or any other instruction (Compute Budget included) is refused.

Kora's own checks add: only the System and registry programs are allowed, only legacy transactions, at most 2 signatures, no priority fee (`max_priority_fee_lamports = 0`), and at most 1,700,000 lamports out of the fee payer per transaction (deposit plus fee). Raise `max_allowed_lamports` on a cluster whose rent is higher.

`allow_transfer` is on only because the plugin narrows it to the deposit. Without the plugin it lets any caller move up to `max_allowed_lamports` out of the fee payer per transaction, so do not copy it into a node that does not run it.

### Why the usage limit is required

A fresh Ed25519 wallet costs nothing. Without a limit, a client can register a wallet, close its account to an address it owns, and keep the deposit, then repeat with the same wallet or a new one. Each round moves 1,684,320 lamports out of Kora's fee payer.

`kora.toml` allows one signed transaction per `user_id`, for good (`max = 1`, no window). The client sends the wallet address as `user_id`, so a wallet that closes its account and registers again is refused.

That does not stop fresh wallets. Kora's limiter keys on the `user_id` from the request, not on the wallet that signs, and with free pricing it takes that value as given: a caller can send a new wallet, or any other string, and get a new quota. `kora config validate` warns about exactly this. To make the limit hold, put an app backend in front of Kora: it authenticates the user, sets `user_id` to that user's id, and calls Kora with an API key or HMAC (`[kora.auth]`) that clients never see. That gives one free registration per user account.

Two more properties of the limit:

- It counts every transaction Kora signs, including one that then fails on chain.
- Without `cache_url`, counts live in memory and reset when Kora restarts. Set `cache_url` (Redis) in `[kora.usage_limit]` for a real deployment.

### Residual risks

- **This configuration does not stop deposit farming.** Without an auth layer (an API key or HMAC backend that sets `user_id` server-side), the usage limit is no protection: an attacker uses a fresh wallet and a fresh `user_id` each time, and drains about 0.00168 SOL from Kora's fee payer per registration, plus the fee. Do not expose this node to the public as configured.
- **Undeployed and unaudited.** The registry has no program ID and no audit, and neither does the plugin. Its PQ signature libraries are pre-1.0 and unaudited.

### Start it

You need Solana CLI 4.4 or later (`solana-test-validator`, `cargo build-sbf`): `Create` uses the System program's `CreateAccountAllowPrefund`, which older validators reject. You also need a Kora build that includes the `pq_key_registry` plugin.

Build the registry at the commit the client pins, and start a local validator with it:

```bash
git clone https://github.com/solana-program/pq-key-registry
cd pq-key-registry
git checkout 81b1258b17b29c2cea8450d0579200dac7a30ae8
cargo build-sbf --manifest-path program/Cargo.toml
export PROGRAM_ID=$(solana-keygen pubkey target/deploy/solana_pq_key_registry_program-keypair.json)
solana-test-validator --reset \
  --bpf-program "$PROGRAM_ID" target/deploy/solana_pq_key_registry_program.so
```

In another shell, from the Kora repository, point `kora.toml` at your program ID, fund a fee payer and start Kora:

```bash
cargo build --release -p kora-cli

cd examples/pq-key-registry
export PROGRAM_ID=$(solana-keygen pubkey /path/to/pq-key-registry/target/deploy/solana_pq_key_registry_program-keypair.json)
: "${PROGRAM_ID:?set PROGRAM_ID first}"
sed -i.bak "s/785QEW6bQVTwo68VEtnZFQkZgTSoUuoQ4uv5C7AxFh3g/$PROGRAM_ID/" kora.toml && rm kora.toml.bak
solana-keygen new --no-bip39-passphrase -o ~/.config/solana/kora-local-fee-payer.json
solana -u localhost airdrop 1 ~/.config/solana/kora-local-fee-payer.json

export KORA_PRIVATE_KEY="$(cat ~/.config/solana/kora-local-fee-payer.json)"
../../target/release/kora --config kora.toml --rpc-url http://127.0.0.1:8899 \
  rpc start --signers-config signers.toml
```

## Try it with the client

The client plays the user. It registers a fresh wallet so it can run unattended. To protect a wallet that holds funds, register that wallet with `--keypair`.

With the validator and the node running, in a third shell:

```bash
cd examples/pq-key-registry/client
PROGRAM_ID=<program id> cargo run --release
PROGRAM_ID=<program id> cargo run --release -- --keypair /path/to/wallet.json
```

Environment variables: `PROGRAM_ID` (required, or `--program-id`), `KORA_URL` (default `http://127.0.0.1:8080`) and `RPC_URL` (default `http://127.0.0.1:8899`). A fresh wallet is written to `keys/<wallet>/wallet.json`. After the transaction lands, the client writes the PQ public keys and root to `keys/<wallet>/keys.json`, the key file the registry's tools read. Both files are owner-only.

Keep the wallet file: it is what opens the update lock, so it is what gets the deposit back. With the registry's CLI (`cargo install --path clients/cli` in the registry repository):

```bash
solana-pq-key-registry close --keypair keys/<wallet>/wallet.json -u localhost \
  --program-id "$PROGRAM_ID" --destination <any address>
```

`close` needs a fee payer with SOL: the wallet itself by default, or `--fee-payer`.

`--write-plugin-fixture <path>` builds a registration with a deposit and one with a zero deposit, offline, and writes them as JSON. The Kora plugin tests run these transactions from `crates/lib/src/tests/pq_key_registry_fixture.json`, so they catch a plugin that misreads what the registry's `create_with_deposit` builds. Regenerate that file with this flag when the pinned registry commit changes.

The client depends on the registry's `solana-pq-key-registry-interface` and `solana-pq-key-registry-keygen` crates by git, pinned to commit `81b1258b17b29c2cea8450d0579200dac7a30ae8`.

Sample output:

```text
wallet:      A57pUzhtZKr2Z9rz6jbPrtCuFkaqAkbxydLwZb58rEZD (keys/A57pUzhtZKr2Z9rz6jbPrtCuFkaqAkbxydLwZb58rEZD)
keys:        0x0101=1,0x0201=1,0x0301=1
root:        nTfwYkJShlZ1f8+4rFo0hkk5YUsYNb7tinJnNTzEHcs=
kora payer:  8FP2L6mpJNQGAUZNpMUZ2ctwazsazszRYGUu9Zx2Ypd6 (1.000000000 SOL)
registry:    7Aizf8dP1E4kxwuCUqdZ8R64xGX59GfqT1HkL25PLgX (deposit 0.001684320 SOL)
registered:  2TMbmZp1wLmmTEPm1ees9XAoFkA8abyKPiQyE8YntdXuELM1nMnRthtP3DF8EGqUujeFS9riRxn9knibKaVHo1K6
on chain:    root matches, 0.001684320 SOL held, account version 1
kora payer:  spent 0.001694320 SOL (deposit plus fees)
key file:    keys/A57pUzhtZKr2Z9rz6jbPrtCuFkaqAkbxydLwZb58rEZD/keys.json
```
