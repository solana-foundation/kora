use std::{fs, io::Write as _, path::Path, str::FromStr};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::Parser;
use serde_json::{Value, json};
use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_pq_key_registry_interface::{
    find_registry_address,
    instruction::create_with_deposit,
    merkle::Hash32,
    state::{ACCOUNT_LEN, Registry},
};
use solana_pq_key_registry_keygen::{
    backend::RustCryptoBackend,
    derive::{WalletSeed, new_lock_nonce},
    kat,
    keyfile::{KeyFile, encode_base64},
    keyset::KeySet,
    tree::{Commitment, checked_commitment},
};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signature::Signature;
use solana_signer::{Signer, null_signer::NullSigner};
use solana_transaction::versioned::VersionedTransaction;

#[derive(Parser)]
#[command(
    about = "Register a wallet's post-quantum key root, with the deposit and fees paid by a Kora node"
)]
struct Args {
    /// The PQ Key Registry program. It has no fixed ID yet: use the address you deployed it at.
    #[arg(long, env = "PROGRAM_ID")]
    program_id: Pubkey,
    #[arg(long, env = "KORA_URL", default_value = "http://127.0.0.1:8080")]
    kora_url: String,
    #[arg(long, env = "RPC_URL", default_value = "http://127.0.0.1:8899")]
    rpc_url: String,
    /// Register this wallet instead of a fresh one.
    #[arg(long)]
    keypair: Option<String>,
    /// Where a fresh wallet and its key file are written.
    #[arg(long, default_value = "keys")]
    keys_dir: String,
    /// Write registration transactions, built offline, as the Kora plugin's test fixture, then exit.
    #[arg(long)]
    write_plugin_fixture: Option<String>,
}

struct Kora {
    http: reqwest::blocking::Client,
    url: String,
}

impl Kora {
    fn call(&self, method: &str, params: Option<Value>) -> Result<Value, String> {
        let mut body = json!({ "jsonrpc": "2.0", "id": 1, "method": method });
        if let Some(p) = params {
            body["params"] = p;
        }
        let resp: Value = self
            .http
            .post(&self.url)
            .json(&body)
            .send()
            .and_then(|r| r.json())
            .map_err(|e| format!("{method}: {e}"))?;
        if let Some(err) = resp.get("error") {
            return Err(format!("{method}: {err}"));
        }
        resp.get("result").cloned().ok_or_else(|| format!("{method}: no result"))
    }

    fn field(&self, method: &str, key: &str) -> Result<String, String> {
        self.call(method, None)?
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{method}: no {key}"))
    }

    fn sign_and_send(&self, tx: &VersionedTransaction, user_id: &str) -> Result<Signature, String> {
        let result = self.call(
            "signAndSendTransaction",
            Some(json!({ "transaction": encode(tx)?, "user_id": user_id })),
        )?;
        let sig = result
            .get("signature")
            .and_then(Value::as_str)
            .ok_or("signAndSendTransaction: no signature")?;
        Signature::from_str(sig).map_err(|e| e.to_string())
    }
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
        .open(path)
        .and_then(|mut f| f.write_all(bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn load_or_create_wallet(args: &Args) -> Result<(Keypair, std::path::PathBuf), String> {
    if let Some(path) = &args.keypair {
        let bytes: Vec<u8> =
            serde_json::from_str(&fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?)
                .map_err(|e| format!("{path}: {e}"))?;
        let wallet = Keypair::try_from(bytes.as_slice()).map_err(|e| format!("{path}: {e}"))?;
        let dir = Path::new(&args.keys_dir).join(wallet.pubkey().to_string());
        return Ok((wallet, dir));
    }
    let wallet = Keypair::new();
    let dir = Path::new(&args.keys_dir).join(wallet.pubkey().to_string());
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let json = serde_json::to_string(&wallet.to_bytes().to_vec()).map_err(|e| e.to_string())?;
    write_private(&dir.join("wallet.json"), json.as_bytes())?;
    Ok((wallet, dir))
}

fn commit(seed: &WalletSeed) -> Result<Commitment, String> {
    let key_set = KeySet::default();
    let schemes: Vec<_> = key_set.entries().map(|(s, _)| s).collect();
    kat::check(&RustCryptoBackend, &schemes).map_err(|e| format!("known-answer tests: {e}"))?;
    checked_commitment(&RustCryptoBackend, seed, &key_set).map_err(|e| format!("self-check: {e}"))
}

fn registration_tx(
    program_id: &Pubkey,
    payer: &Pubkey,
    wallet: &Keypair,
    seed: &WalletSeed,
    root: Hash32,
    deposit: u64,
    blockhash: Hash,
) -> Result<(VersionedTransaction, Hash32), String> {
    let lock_nonce = new_lock_nonce();
    let lock = seed.lock(&lock_nonce);
    let ixs =
        create_with_deposit(program_id, payer, &wallet.pubkey(), deposit, root, lock_nonce, lock);
    let message = Message::new_with_blockhash(&ixs, Some(payer), &blockhash);
    let fee_payer = NullSigner::new(payer);
    let tx = VersionedTransaction::try_new(
        VersionedMessage::Legacy(message),
        &[&fee_payer as &dyn Signer, wallet],
    )
    .map_err(|e| format!("sign: {e}"))?;
    Ok((tx, lock))
}

fn encode(tx: &VersionedTransaction) -> Result<String, String> {
    wincode::serialize(tx).map(|wire| STANDARD.encode(wire)).map_err(|e| format!("serialize: {e}"))
}

fn fetch_registry(
    rpc: &RpcClient,
    program_id: &Pubkey,
    wallet: &Pubkey,
) -> Result<(Pubkey, u64, Option<Registry>), String> {
    let address = find_registry_address(program_id, wallet).0;
    let account = rpc
        .get_account_with_commitment(&address, CommitmentConfig::confirmed())
        .map_err(|e| e.to_string())?
        .value;
    let Some(account) = account else {
        return Ok((address, 0, None));
    };
    if account.owner != *program_id {
        return Ok((address, account.lamports, None));
    }
    let reg = Registry::unpack_initialized(&account.data)
        .filter(|r| r.wallet == wallet.to_bytes())
        .ok_or_else(|| format!("registry account {address} is malformed"))?;
    Ok((address, account.lamports, Some(reg)))
}

fn sol(lamports: u64) -> String {
    format!("{:.9} SOL", lamports as f64 / 1e9)
}

fn write_plugin_fixture(program_id: &Pubkey, path: &str) -> Result<(), String> {
    const FIXTURE_RENT: u64 = 1_684_320;
    let payer = Keypair::new().pubkey();
    let wallet = Keypair::new();
    let seed = WalletSeed::from_keypair(&wallet);
    let root = commit(&seed)?.root();
    let b64 = |deposit| {
        registration_tx(program_id, &payer, &wallet, &seed, root, deposit, Hash::default())
            .and_then(|(tx, _)| encode(&tx))
    };
    let fixture = json!({
        "generated_by": "examples/pq-key-registry/client --write-plugin-fixture",
        "pq_key_registry_rev": "81b1258b17b29c2cea8450d0579200dac7a30ae8",
        "program_id": program_id.to_string(),
        "fee_payer": payer.to_string(),
        "wallet": wallet.pubkey().to_string(),
        "rent": FIXTURE_RENT,
        "deposit_transaction": b64(FIXTURE_RENT)?,
        "zero_deposit_transaction": b64(0)?,
    });
    let text = serde_json::to_string_pretty(&fixture).map_err(|e| e.to_string())?;
    fs::write(path, text + "\n").map_err(|e| format!("{path}: {e}"))
}

fn run() -> Result<(), String> {
    let args = Args::parse();
    if let Some(path) = &args.write_plugin_fixture {
        return write_plugin_fixture(&args.program_id, path);
    }
    let rpc = RpcClient::new_with_commitment(args.rpc_url.clone(), CommitmentConfig::confirmed());
    let kora = Kora { http: reqwest::blocking::Client::new(), url: args.kora_url.clone() };

    let (wallet, dir) = load_or_create_wallet(&args)?;
    let seed = WalletSeed::from_keypair(&wallet);
    println!("wallet:      {} ({})", wallet.pubkey(), dir.display());

    let (registry, held, existing) = fetch_registry(&rpc, &args.program_id, &wallet.pubkey())?;
    if let Some(reg) = existing {
        return Err(format!(
            "already registered at {registry} (root {})",
            encode_base64(&reg.root)
        ));
    }

    let commitment = commit(&seed)?;
    let root = commitment.root();
    println!("keys:        {}", commitment.key_set);
    println!("root:        {}", encode_base64(&root));

    let payer = Pubkey::from_str(&kora.field("getPayerSigner", "signer_address")?)
        .map_err(|e| e.to_string())?;
    let rent =
        rpc.get_minimum_balance_for_rent_exemption(ACCOUNT_LEN).map_err(|e| e.to_string())?;
    let deposit = rent.saturating_sub(held);
    let payer_before = rpc.get_balance(&payer).map_err(|e| e.to_string())?;
    println!("kora payer:  {payer} ({})", sol(payer_before));
    println!("registry:    {registry} (deposit {})", sol(deposit));

    let blockhash =
        Hash::from_str(&kora.field("getBlockhash", "blockhash")?).map_err(|e| e.to_string())?;
    let (tx, lock) =
        registration_tx(&args.program_id, &payer, &wallet, &seed, root, deposit, blockhash)?;

    let sig = kora.sign_and_send(&tx, &wallet.pubkey().to_string())?;
    println!("registered:  {sig}");

    let (_, lamports, reg) = fetch_registry(&rpc, &args.program_id, &wallet.pubkey())?;
    let reg = reg.ok_or("the registry account is missing after the transaction landed")?;
    if reg.root != root || reg.lock != lock {
        return Err("the registry account does not hold the root and lock just sent".into());
    }
    let payer_after = rpc.get_balance(&payer).map_err(|e| e.to_string())?;
    println!(
        "on chain:    root matches, {} held, account version {}",
        sol(lamports),
        reg.account_version
    );
    println!(
        "kora payer:  spent {} (deposit plus fees)",
        sol(payer_before.saturating_sub(payer_after))
    );

    let key_file = dir.join("keys.json");
    if !key_file.exists() {
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        write_private(&key_file, KeyFile::from_commitment(&commitment).to_json().as_bytes())?;
        println!("key file:    {}", key_file.display());
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
