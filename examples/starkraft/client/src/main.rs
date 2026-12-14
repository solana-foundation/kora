use std::{
    path::Path,
    str::FromStr,
    thread::sleep,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::Parser;
use fips204::{ml_dsa_44, traits::SerDes};
use serde_json::{Value, json};
use solana_commitment_config::CommitmentConfig;
use solana_hash::Hash;
use solana_instruction::Instruction;
use solana_keypair::Keypair;
use solana_message::{
    VersionedMessage,
    v1::{MAX_TRANSACTION_SIZE, Message as V1Message, TransactionConfig},
};
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_rpc_client_api::config::RpcTransactionConfig;
use solana_signature::Signature;
use solana_signer::{Signer, null_signer::NullSigner};
use solana_transaction::versioned::VersionedTransaction;
use stark_protocol::hash::HostSha256;
use stark_solver::{
    bundle::Bundle,
    scheduler::{COMPUTE_BUDGET_ID, TxFormat, set_compute_unit_limit},
    submit::{
        chunk_ixs, close_ix, committed_plan, consume_ix, create_session_ixs, decode_error,
        entry_address, finalize_ixs, lookup, read_session, register_ix, resume_index,
        statement_key,
    },
};
use starkraft_registry::PqAlg;
use starkraft_verifier_interface::state::{SESSION_LEN, STATUS_VERIFIED};

const VERIFIER: Pubkey = Pubkey::from_str_const("CRo58HKbghnHac1v1wdTLkC5sEYgw6mzcTF1bGfbTkc5");
const REGISTRY: Pubkey = Pubkey::from_str_const("89fZb7X3Aeh6Wrafw21iPsUCxvrfcTz5yK3Qu4gwSZe8");
const ALG: PqAlg = PqAlg::MlDsa44;
const FINISH_CU_LIMIT: u32 = 140_000;
const LOADED_ACCOUNTS_DATA_LIMIT: u32 = 2 << 20;
const MAX_ATTEMPTS: usize = 4;
const KORA_UPSTREAM_RPC_ERROR: i64 = -32093;

#[derive(Parser)]
#[command(
    about = "Register a post-quantum key in the Starkraft registry, fees and rent paid by a Kora node"
)]
struct Args {
    #[arg(long, env = "KORA_URL", default_value = "http://127.0.0.1:8080")]
    kora_url: String,
    #[arg(long, env = "RPC_URL", default_value = "https://api.devnet.solana.com")]
    rpc_url: String,
    /// Sent as `user_id` on every request; Kora keys its usage limits on it.
    #[arg(long, env = "KORA_USER_ID", default_value = "demo-user")]
    user_id: String,
    /// Session lifetime in slots; the Kora plugin rejects more than its `max_session_slots`.
    #[arg(long, default_value_t = 4_500)]
    ttl_slots: u64,
    /// Where the fresh Ed25519 keypair and ML-DSA-44 key pair are written before registering.
    #[arg(long, default_value = "keys")]
    keys_dir: String,
    /// Prove and verify locally, then build every transaction offline; contacts neither Kora nor an RPC.
    #[arg(long)]
    prove_only: bool,
    /// Write the create and finish transactions, built offline, as the Kora plugin's test fixture, then exit.
    #[arg(long)]
    write_plugin_fixture: Option<String>,
}

struct Registration {
    old: Keypair,
    pq_public_key: Vec<u8>,
    pq_secret_key: Vec<u8>,
    pq_key_hash: [u8; 32],
    bundle: Bundle,
    chunks: Vec<(usize, usize)>,
    links: Vec<[u8; 32]>,
}

impl Registration {
    fn old_pubkey(&self) -> [u8; 32] {
        self.old.pubkey().to_bytes()
    }

    fn save_keys(&self, keys_dir: &Path) -> Result<(), String> {
        let dir = keys_dir.join(self.old.pubkey().to_string());
        let mut dir_builder = std::fs::DirBuilder::new();
        dir_builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir_builder, 0o700);
        dir_builder.create(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let write = |name: &str, bytes: &[u8]| {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            options
                .open(dir.join(name))
                .and_then(|mut file| std::io::Write::write_all(&mut file, bytes))
                .map_err(|e| format!("{name}: {e}"))
        };
        write(
            "old-ed25519.json",
            serde_json::to_string(&self.old.to_bytes().to_vec())
                .map_err(|e| e.to_string())?
                .as_bytes(),
        )?;
        write("ml-dsa-44.pk", &self.pq_public_key)?;
        write("ml-dsa-44.sk", &self.pq_secret_key)?;
        println!("keys:        {}", dir.display());
        Ok(())
    }

    fn create_ixs(
        &self,
        payer: &Pubkey,
        session: &Pubkey,
        rent: u64,
        expiration: u64,
    ) -> Result<Vec<Instruction>, String> {
        create_session_ixs(
            &VERIFIER,
            payer,
            session,
            payer,
            &self.bundle,
            rent,
            SESSION_LEN,
            expiration,
            &self.chunks,
            &self.links,
        )
    }

    fn chunk_ixs(&self, session: &Pubkey, i: usize) -> Vec<Instruction> {
        chunk_ixs(&VERIFIER, session, &self.bundle, &self.chunks, &self.links, i)
    }

    fn finish_ixs(&self, payer: &Pubkey, session: &Pubkey) -> Vec<Instruction> {
        vec![
            set_compute_unit_limit(FINISH_CU_LIMIT),
            register_ix(
                &REGISTRY,
                session,
                payer,
                &self.old_pubkey(),
                ALG as u16,
                &self.pq_key_hash,
            ),
            consume_ix(&VERIFIER, session, payer, &self.bundle.context),
            close_ix(&VERIFIER, session, payer),
        ]
    }
}

fn prepare() -> Result<Registration, String> {
    let old = Keypair::new();
    let (pq_pk, pq_sk) = ml_dsa_44::try_keygen().map_err(|e| format!("ML-DSA-44 keygen: {e}"))?;
    let pq_raw = pq_pk.into_bytes();
    let pq_key_hash = starkraft_registry::pq_key_hash::<HostSha256>(ALG, &pq_raw);
    let context = starkraft_registry::migration_context::<HostSha256>(
        &REGISTRY.to_bytes(),
        &old.pubkey().to_bytes(),
        ALG as u16,
        &pq_key_hash,
    );

    println!("old key:     {}", old.pubkey());
    println!("pq key:      {} {}", ALG.name(), hex::encode(pq_key_hash));
    println!("context:     {}", hex::encode(context));

    let t = Instant::now();
    let (digest, wire) =
        stark_prover::stream::prove(&stark_verifier::CFG_KEY, old.secret_bytes(), &context)?;
    let prove_time = t.elapsed();
    if statement_key(&digest) != old.pubkey().to_bytes() {
        return Err("the proof's statement is not the old public key".into());
    }
    let bundle = Bundle { digest, context, wire };
    println!(
        "proof:       {} bytes, config {}, proved in {prove_time:.1?}",
        bundle.wire.len(),
        bundle.config_id()?
    );

    let t = Instant::now();
    let mut session = stark_verifier::Session::default_boxed();
    session
        .init(bundle.config_id()?, &bundle.digest, &bundle.context)
        .map_err(|e| format!("{e:?}"))?;
    let (_, result) = session
        .step::<HostSha256>(&bundle.wire)
        .map_err(|e| format!("local verification rejected the proof: {e:?}"))?;
    if result != stark_verifier::StepResult::Complete {
        return Err("local verification: proof incomplete".into());
    }
    println!("local check: VALID in {:.1?}", t.elapsed());

    let (chunks, links) = committed_plan(&VERIFIER, &bundle, TxFormat::V1)?;
    Ok(Registration {
        old,
        pq_public_key: pq_raw.to_vec(),
        pq_secret_key: pq_sk.into_bytes().to_vec(),
        pq_key_hash,
        bundle,
        chunks,
        links,
    })
}

fn build_tx(
    ixs: &[Instruction],
    payer: &Pubkey,
    session: Option<&Keypair>,
    blockhash: Hash,
) -> Result<VersionedTransaction, String> {
    let (budget, rest): (Vec<&Instruction>, Vec<&Instruction>) =
        ixs.iter().partition(|ix| ix.program_id == COMPUTE_BUDGET_ID);
    let [limit] = budget.as_slice() else {
        return Err("expected exactly one compute-unit-limit instruction".into());
    };
    let units = limit
        .data
        .get(1..5)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or("malformed compute-unit-limit instruction")?;
    let config = TransactionConfig::empty()
        .with_compute_unit_limit(units)
        .with_loaded_accounts_data_size_limit(LOADED_ACCOUNTS_DATA_LIMIT);
    let rest: Vec<Instruction> = rest.into_iter().cloned().collect();
    let message = V1Message::try_compile_with_config(payer, &rest, blockhash, config)
        .map_err(|e| format!("compile: {e:?}"))?;
    let fee_payer = NullSigner::new(payer);
    let mut signers: Vec<&dyn Signer> = vec![&fee_payer];
    if let Some(s) = session {
        signers.push(s);
    }
    VersionedTransaction::try_new(VersionedMessage::V1(message), &signers)
        .map_err(|e| format!("sign: {e}"))
}

fn encode(tx: &VersionedTransaction) -> Result<Vec<u8>, String> {
    wincode::serialize(tx).map_err(|e| format!("serialize: {e}"))
}

fn dry_run(reg: &Registration) -> Result<(), String> {
    let payer = Keypair::new().pubkey();
    let session = Keypair::new();
    let mut txs = vec![build_tx(
        &reg.create_ixs(&payer, &session.pubkey(), 0, 0)?,
        &payer,
        Some(&session),
        Hash::default(),
    )?];
    for i in 1..reg.chunks.len() {
        txs.push(build_tx(&reg.chunk_ixs(&session.pubkey(), i), &payer, None, Hash::default())?);
    }
    txs.push(build_tx(&reg.finish_ixs(&payer, &session.pubkey()), &payer, None, Hash::default())?);
    let sizes = txs
        .iter()
        .map(encode)
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .map(Vec::len)
        .collect::<Vec<_>>();
    let max = sizes.iter().copied().max().unwrap_or(0);
    if max > MAX_TRANSACTION_SIZE {
        return Err(format!(
            "a transaction is {max} bytes, over the {MAX_TRANSACTION_SIZE}-byte V1 limit"
        ));
    }
    println!(
        "plan:        {} V1 transactions (1 create, {} verify, 1 register+consume+close), largest {max} bytes",
        txs.len(),
        reg.chunks.len() - 1
    );
    println!("session:     {SESSION_LEN} bytes");
    Ok(())
}

struct Kora {
    http: reqwest::blocking::Client,
    url: String,
    user_id: String,
}

struct KoraFailure {
    retryable: bool,
    message: String,
}

impl KoraFailure {
    fn local(message: impl ToString) -> Self {
        Self { retryable: false, message: message.to_string() }
    }
}

impl From<KoraFailure> for String {
    fn from(failure: KoraFailure) -> Self {
        failure.message
    }
}

impl Kora {
    fn call(&self, method: &str, params: Option<Value>) -> Result<Value, KoraFailure> {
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
            .map_err(|e| KoraFailure { retryable: true, message: format!("{method}: {e}") })?;
        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(Value::as_i64);
            return Err(KoraFailure {
                retryable: code.is_none_or(|code| code == KORA_UPSTREAM_RPC_ERROR),
                message: format!("{method}: {err}"),
            });
        }
        resp.get("result")
            .cloned()
            .ok_or_else(|| KoraFailure::local(format!("{method}: no result")))
    }

    fn field(&self, method: &str, key: &str) -> Result<String, String> {
        self.call(method, None)
            .map_err(String::from)?
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("{method}: no {key}"))
    }

    fn payer(&self) -> Result<Pubkey, String> {
        Pubkey::from_str(&self.field("getPayerSigner", "signer_address")?)
            .map_err(|e| e.to_string())
    }

    fn sign_and_send(
        &self,
        ixs: &[Instruction],
        payer: &Pubkey,
        session: Option<&Keypair>,
    ) -> Result<Signature, KoraFailure> {
        let blockhash = self
            .call("getBlockhash", None)?
            .get("blockhash")
            .and_then(Value::as_str)
            .and_then(|hash| Hash::from_str(hash).ok())
            .ok_or_else(|| KoraFailure::local("getBlockhash: no blockhash"))?;
        let tx = build_tx(ixs, payer, session, blockhash)
            .and_then(|tx| encode(&tx))
            .map_err(KoraFailure::local)?;
        let result = self.call(
            "signAndSendTransaction",
            Some(json!({ "transaction": STANDARD.encode(tx), "user_id": self.user_id })),
        )?;
        result
            .get("signature")
            .and_then(Value::as_str)
            .and_then(|sig| Signature::from_str(sig).ok())
            .ok_or_else(|| KoraFailure::local("signAndSendTransaction: no signature"))
    }
}

fn compute_units(rpc: &RpcClient, sig: &Signature) -> Result<u64, String> {
    let cfg = RpcTransactionConfig {
        commitment: Some(CommitmentConfig::confirmed()),
        max_supported_transaction_version: Some(1),
        ..Default::default()
    };
    let meta = rpc
        .get_transaction_with_config(sig, cfg)
        .map_err(|e| format!("{sig}: {e}"))?
        .transaction
        .meta
        .ok_or_else(|| format!("{sig}: no transaction meta"))?;
    Ok(Option::<u64>::from(meta.compute_units_consumed).unwrap_or(0))
}

fn sol(lamports: u64) -> String {
    format!("{:.9} SOL", lamports as f64 / 1e9)
}

fn register(args: &Args, reg: &Registration) -> Result<(), String> {
    let kora = Kora {
        http: reqwest::blocking::Client::new(),
        url: args.kora_url.clone(),
        user_id: args.user_id.clone(),
    };
    let rpc = RpcClient::new_with_commitment(args.rpc_url.clone(), CommitmentConfig::confirmed());
    reg.save_keys(Path::new(&args.keys_dir))?;
    let payer = kora.payer()?;
    let balance_before = rpc.get_balance(&payer).map_err(|e| e.to_string())?;
    let rent =
        rpc.get_minimum_balance_for_rent_exemption(SESSION_LEN).map_err(|e| e.to_string())?;
    let expiration = rpc.get_slot().map_err(|e| e.to_string())? + args.ttl_slots;
    let session = Keypair::new();
    println!("kora payer:  {payer} ({})", sol(balance_before));
    println!(
        "session:     {} (rent {}, expires at slot {expiration})",
        session.pubkey(),
        sol(rent)
    );

    let mut total_cu = 0;
    let mut sent = |label: String, sig: Signature| {
        let cu = compute_units(&rpc, &sig).unwrap_or_else(|e| {
            eprintln!("{label}: landed, compute units unavailable: {e}");
            0
        });
        total_cu += cu;
        println!("{label:<12} {sig} {cu:>8} CU");
    };

    let sig = kora
        .sign_and_send(
            &reg.create_ixs(&payer, &session.pubkey(), rent, expiration)?,
            &payer,
            Some(&session),
        )
        .map_err(|e| decode_error(&e.message, false))?;
    sent("create".into(), sig);

    let mut i = 1;
    let mut attempts = 0;
    while i < reg.chunks.len() {
        match kora
            .sign_and_send(&reg.chunk_ixs(&session.pubkey(), i), &payer, None)
            .map(|sig| sent(format!("verify {i}"), sig))
        {
            Ok(()) => {
                i += 1;
                attempts = 0;
            }
            Err(e) => {
                let view = read_session(&rpc, &VERIFIER, &session.pubkey())?;
                let now = resume_index(&reg.chunks, view.accepted(), reg.bundle.wire.len())?;
                if now > i {
                    i = now;
                    continue;
                }
                attempts += 1;
                if !e.retryable || attempts >= MAX_ATTEMPTS {
                    return Err(format!("verify {i}: {}", decode_error(&e.message, false)));
                }
                eprintln!("verify {i} failed, retrying: {}", e.message);
                sleep(Duration::from_secs(2));
            }
        }
    }
    if read_session(&rpc, &VERIFIER, &session.pubkey())?.header.status != STATUS_VERIFIED {
        let sig = kora.sign_and_send(&finalize_ixs(&VERIFIER, &session.pubkey()), &payer, None)?;
        sent("finalize".into(), sig);
    }

    let sig = kora.sign_and_send(&reg.finish_ixs(&payer, &session.pubkey()), &payer, None)?;
    sent("register".into(), sig);

    let balance_after = rpc.get_balance(&payer).map_err(|e| e.to_string())?;
    println!("total:       {total_cu} CU");
    println!(
        "kora payer:  {} -> {} (spent {})",
        sol(balance_before),
        sol(balance_after),
        sol(balance_before.saturating_sub(balance_after))
    );

    let entry = lookup(&rpc, &REGISTRY, &reg.old_pubkey())?.ok_or("registry entry not found")?;
    println!("entry:       {}", entry_address(&REGISTRY, &reg.old_pubkey()));
    println!("  old key:   {}", Pubkey::new_from_array(entry.old_pubkey));
    println!(
        "  pq key:    {} {}",
        PqAlg::from_id(entry.alg).map_or("unknown", |a| a.name()),
        hex::encode(entry.pq_key_hash)
    );
    println!("  receipt:   {}", hex::encode(entry.receipt));
    println!("  slot:      {}", entry.slot);
    Ok(())
}

fn write_plugin_fixture(reg: &Registration, path: &str) -> Result<(), String> {
    const FIXTURE_RENT: u64 = 49_388_500;
    const FIXTURE_EXPIRATION_SLOT: u64 = 5_500;
    let payer = Keypair::new().pubkey();
    let session = Keypair::new();
    let b64 = |tx: VersionedTransaction| encode(&tx).map(|bytes| STANDARD.encode(bytes));
    let create = b64(build_tx(
        &reg.create_ixs(&payer, &session.pubkey(), FIXTURE_RENT, FIXTURE_EXPIRATION_SLOT)?,
        &payer,
        Some(&session),
        Hash::default(),
    )?)?;
    let finish =
        b64(build_tx(&reg.finish_ixs(&payer, &session.pubkey()), &payer, None, Hash::default())?)?;
    let fixture = json!({
        "generated_by": "examples/starkraft/client --write-plugin-fixture",
        "starkraft_rev": "447769e3bcf8faa72374bd6f17f6032a1df48454",
        "fee_payer": payer.to_string(),
        "session": session.pubkey().to_string(),
        "rent": FIXTURE_RENT,
        "expiration_slot": FIXTURE_EXPIRATION_SLOT,
        "create_transaction": create,
        "finish_transaction": finish,
    });
    let text = serde_json::to_string_pretty(&fixture).map_err(|e| e.to_string())?;
    std::fs::write(path, text + "\n").map_err(|e| format!("{path}: {e}"))
}

fn run() -> Result<(), String> {
    let args = Args::parse();
    let reg = prepare()?;
    if let Some(path) = &args.write_plugin_fixture {
        return write_plugin_fixture(&reg, path);
    }
    dry_run(&reg)?;
    if args.prove_only {
        return Ok(());
    }
    register(&args, &reg)
}

fn main() {
    if let Err(e) = run() {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
