## Post-Quantum Accounts with Kora and Vector

**Experimental, devnet only.** Kora pays the fees for transactions authorized by a post-quantum key
through the [Vector](https://github.com/blueshift-gg/vector) program. The client signs up an ML-DSA-44
and a Falcon-512 account, then writes a memo from each. The user never holds SOL: every transaction
pays Kora back in devnet USDC.

The node runs the `vector_pqc_only` plugin, which sponsors only Vector activity of post-quantum
schemes. It targets `74mXFW7BSAAwc6zQC2uYKuDcWnz17HHXMWqLnEeg9BJv`, a devnet deployment of a
[Vector fork](https://github.com/tiago18c/vector), so the fee payer trusts that program's upgrade authority. What the plugin accepts and why is
in the [kora-operator configuration reference](../../.claude/skills/kora-operator/references/configuration.md#sponsoring-only-post-quantum-vector-accounts).

The client signs with [solana-keychain](https://github.com/solana-foundation/solana-keychain)
(`MemoryPqcSigner`, `VectorSigner`), pinned to its `feat/pqc-signers` branch because its
post-quantum signers are not on its main branch or crates.io. They are unaudited.

### Sample Output

```bash
Kora fee payer: 8sp8sQn58byvZ9zvB3GCqhXYKCSusD8CroxKDZmdGXim, paid at 8sp8sQn58byvZ9zvB3GCqhXYKCSusD8CroxKDZmdGXim
Wallet paying signup: 4sifPv1PJ1JwDwgkTXnQfCVK7JzCmDDJx8ucu7miKE6o
ML-DSA-44: signed up 4GeT4mmSoMMMK1MKJFVySwBcVGKir4Giyp3L1CmSk5Xf for 7675864 USDC base units in 3RbDDYHvx88V2kK6fhP5hUEhgGJ3xs1kR1snvZQ3aMcT72cxt6R7nZWvWiVpYBCCRQASYGJKfBYi2ahHumjSFhLW
ML-DSA-44: wrote a memo from 4GeT4mmSoMMMK1MKJFVySwBcVGKir4Giyp3L1CmSk5Xf for 667 USDC base units in 5i9WLwdfsfNhiRHwS4CjP2z6cZ8DBWfPz3nQM46AXdKXbb3wYDt9xzsJ6cvb2crdjXZdY4MUMf9S9otRuPqJZYYP
Falcon-512: signed up 5b9TwZ7xYFydUiqmuXB13Jr9zGoA4RukdWEaYzhv9uun for 523544 USDC base units in 59chYSKRaudHPVMjcYhZyFcW7xaL2jmf2sfikF2Mmi8kScRas8JVEtjxrbJCvRCFqBzGjS3i3CooXRtop7CXKa9A
Falcon-512: wrote a memo from 5b9TwZ7xYFydUiqmuXB13Jr9zGoA4RukdWEaYzhv9uun for 667 USDC base units in 4RpcSgXgptqbK38G1xK2C3nQ6c3FfB4se2bckyXAehCzRzYsn1SFknXCHDKsZ8FbdvpRmKkBWyEA5ZcwYgTHR14P
```

### How it works

A Vector account is a PDA derived from a scheme byte and the hash of a public key. The program
verifies the post-quantum signature itself, so Kora's Ed25519 fee payer signature only pays the
fee. Each Vector account has a system PDA the program signs as inside `Passthrough`; it owns the
account's USDC.

1. **Signup**, signed by the user's Ed25519 wallet: Vector `Initialize` (three instructions for
   ML-DSA-44, one for Falcon-512), an ATA `CreateIdempotent` for the system PDA's USDC account, a
   USDC transfer into it, and a USDC payment to Kora.
2. **Use:** `Advance` carries the post-quantum signature over the whole transaction, and
   `Passthrough` signs as the system PDA to write a memo and pay Kora from the Vector account's USDC.

They cannot share a transaction or bundle: `Initialize` sets the nonce that the `Advance` signature
covers. Both are V1 transactions sent with `signAndSendTransaction`, and each payment is sized from
`estimateTransactionFee`.

### What is quantum-safe

- **Quantum-safe:** the Vector account. Only a valid ML-DSA-44 or Falcon-512 signature can make it
  act, its payment to Kora included.
- **Not quantum-safe:** the user's Ed25519 wallet that pays for signup, and Kora's fee payer key. A
  recovered fee payer key controls the fee payer's SOL and the USDC Kora has been paid, but no user
  funds and no Vector account.

### Pricing and costs

Margin pricing with `margin = 0` charges the transaction fee plus the fee payer's outflow, such as
rent, and earns nothing. Signup is not free because the key holder can recover the rent with a
Vector `Close`. `price_source = "Mock"` prices devnet USDC at 0.0075 SOL; use `Jupiter` and the
mainnet mint anywhere else.

| | Compute | Rent Kora pays and charges back | Charged in USDC (Mock) |
| --- | --- | --- | --- |
| Falcon-512 signup | ~66K CU | ~0.0032 SOL + ~0.0008 SOL USDC account | ~0.52 |
| ML-DSA-44 signup | ~1.11M CU | ~0.0568 SOL + ~0.0008 SOL USDC account | ~7.68 |
| Falcon-512 memo | ~214K CU | | ~0.0007 |
| ML-DSA-44 memo | ~299K CU | | ~0.0007 |

Measured on devnet; rent varies by cluster. `max_allowed_lamports = 70_000_000` fits one ML-DSA-44
signup, and `global_rate_limit` caps the whole node (`rate_limit` is per connection only).

### Things to know

- **V1 compute limits are not signed by the user.** No Vector signature covers
  `compute_unit_limit` or `loaded_accounts_data_size_limit`, so anyone handling the transaction
  before Kora signs can change them.
- **Lighthouse is off.** On `signTransaction` its assertion changes the message the `Advance`
  signature covers. On `signAndSendTransaction`, the only method used here, it adds nothing.
- **Winternitz and XMSS** are one-time or limited-use keys. The plugin accepts them; this client
  does not use them.

### Run it

Install `kora` from this repository (`just install`). Generate an API key once with
`openssl rand -hex 32`, then export the same values in both the server and the client shell:

```bash
export KORA_API_KEY=<the generated key>
export SOLANA_DEVNET_RPC_URL=<your devnet RPC URL>
```

Fund the fee payer with devnet SOL (~0.06 SOL per ML-DSA-44 signup in flight) and create its USDC
account, where Kora is paid:

```bash
solana airdrop 1 <fee payer address> --url devnet
spl-token create-account 4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU --owner <fee payer address> \
  --fee-payer <a funded devnet keypair> --url devnet
```

Start the node:

```bash
export KORA_PRIVATE_KEY=<base58 devnet keypair>
./scripts/start-kora.sh
```

Run the client with a wallet holding devnet USDC from [faucet.circle.com](https://faucet.circle.com)
(no SOL needed). It reads `KORA_URL`, default `http://localhost:8080`:

```bash
export WALLET_KEYPAIR=<path to the wallet's keypair file>
cd client
cargo run
```

Each run generates two fresh keys and signs both up. The keys are never saved, so each run's
accounts, with their rent and remaining USDC, are left behind on devnet.
