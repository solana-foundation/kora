use std::{str::FromStr, sync::Arc};

use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use serde_json::{json, Value};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_commitment_config::CommitmentConfig;
use solana_compute_budget::compute_budget_limits::{
    MAX_COMPUTE_UNIT_LIMIT, MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES,
};
use solana_keychain::{
    MemoryPqcSigner, ModifyingSigner, PqcScheme, PqcSigner, SignerError, SolanaSigner,
    VectorExpiry, VectorNonceSource, VectorSigner, VectorSignerConfig, VectorState,
};
use solana_message::{v1, VersionedMessage};
use solana_sdk::{
    hash::Hash,
    instruction::Instruction,
    pubkey::Pubkey,
    signature::{read_keypair_file, Keypair, Signature},
    signer::Signer,
};
use solana_transaction::versioned::VersionedTransaction;
use spl_associated_token_account_interface::{
    address::get_associated_token_address, instruction::create_associated_token_account_idempotent,
};
use spl_memo_interface::instruction::build_memo;
use spl_token_interface::instruction::transfer_checked;
use vector_core::{Scheme, VectorAccount, FALCON512, MLDSA44};

const VECTOR_USDC_FUNDING: u64 = 100_000;
const USAGE_COMPUTE_UNIT_LIMIT: u32 = 400_000;

fn scheme_name(scheme: PqcScheme) -> &'static str {
    match scheme {
        PqcScheme::MlDsa44 => "ML-DSA-44",
        PqcScheme::Falcon512 => "Falcon-512",
    }
}

fn vector_scheme(scheme: PqcScheme) -> &'static Scheme {
    match scheme {
        PqcScheme::MlDsa44 => &MLDSA44,
        PqcScheme::Falcon512 => &FALCON512,
    }
}

struct DevnetNonceSource(Arc<RpcClient>);

#[async_trait::async_trait]
impl VectorNonceSource for DevnetNonceSource {
    async fn vector_state(&self, vector: &Pubkey) -> Result<VectorState, SignerError> {
        let response = self
            .0
            .get_account_with_commitment(vector, CommitmentConfig::confirmed())
            .await
            .map_err(|_| {
                SignerError::remote_api(format!("devnet RPC getAccountInfo for {vector} failed"))
            })?;
        let account = response
            .value
            .ok_or_else(|| SignerError::remote_api(format!("{vector} does not exist")))?;
        let header = VectorAccount::header(&account.data)
            .map_err(|_| SignerError::remote_api(format!("{vector} is not a Vector account")))?;
        Ok(VectorState { nonce: header.nonce, slot: response.context.slot })
    }
}

struct Usdc {
    mint: Pubkey,
    decimals: u8,
}

impl Usdc {
    fn transfer(
        &self,
        source_owner: &Pubkey,
        destination_owner: &Pubkey,
        amount: u64,
    ) -> Instruction {
        transfer_checked(
            &spl_token_interface::id(),
            &get_associated_token_address(source_owner, &self.mint),
            &self.mint,
            &get_associated_token_address(destination_owner, &self.mint),
            source_owner,
            &[],
            amount,
            self.decimals,
        )
        .expect("the SPL Token program ID is valid")
    }
}

struct Kora {
    http: reqwest::Client,
    url: String,
    api_key: String,
}

struct Sponsor {
    fee_payer: Pubkey,
    payment_address: Pubkey,
    usdc: Usdc,
}

impl Kora {
    async fn call(&self, method: &str, params: Value) -> Result<Value> {
        let response = self
            .http
            .post(&self.url)
            .header("x-api-key", &self.api_key)
            .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .send()
            .await?;
        let status = response.status();
        let body = response.text().await?;
        let response: Value = serde_json::from_str(&body)
            .with_context(|| format!("Kora {method} returned {status}: {body}"))?;
        if let Some(error) = response.get("error") {
            bail!("Kora {method} failed: {error}");
        }
        if !status.is_success() {
            bail!("Kora {method} returned {status}: {body}");
        }
        Ok(response["result"].clone())
    }

    async fn payer_signer(&self) -> Result<(Pubkey, Pubkey)> {
        let result = self.call("getPayerSigner", json!([])).await?;
        let address = |field: &str| -> Result<Pubkey> {
            let address = result[field]
                .as_str()
                .ok_or_else(|| anyhow!("getPayerSigner returned no {field}"))?;
            Ok(Pubkey::from_str(address)?)
        };
        Ok((address("signer_address")?, address("payment_address")?))
    }

    async fn usdc(&self, rpc: &RpcClient) -> Result<Usdc> {
        let result = self.call("getSupportedTokens", json!([])).await?;
        let mint = result["tokens"][0]
            .as_str()
            .ok_or_else(|| anyhow!("getSupportedTokens returned no token"))?;
        let mint = Pubkey::from_str(mint)?;
        let decimals = rpc
            .get_token_supply(&mint)
            .await
            .map_err(|_| anyhow!("devnet RPC getTokenSupply for {mint} failed"))?
            .decimals;
        Ok(Usdc { mint, decimals })
    }

    async fn blockhash(&self) -> Result<Hash> {
        let result = self.call("getBlockhash", json!([])).await?;
        let blockhash =
            result["blockhash"].as_str().ok_or_else(|| anyhow!("getBlockhash returned none"))?;
        Ok(Hash::from_str(blockhash)?)
    }

    fn transaction(
        fee_payer: &Pubkey,
        instructions: &[Instruction],
        blockhash: Hash,
        compute_unit_limit: u32,
        signers: &[&Keypair],
    ) -> Result<VersionedTransaction> {
        let config = v1::TransactionConfig::empty()
            .with_compute_unit_limit(compute_unit_limit)
            .with_loaded_accounts_data_size_limit(MAX_LOADED_ACCOUNTS_DATA_SIZE_BYTES.get());
        let message = VersionedMessage::V1(v1::Message::try_compile_with_config(
            fee_payer,
            instructions,
            blockhash,
            config,
        )?);
        let required = usize::from(message.header().num_required_signatures);
        let mut signatures = vec![Signature::default(); required];
        let message_bytes = message.serialize();
        for signer in signers {
            let slot = message.static_account_keys()[..required]
                .iter()
                .position(|key| *key == signer.pubkey())
                .ok_or_else(|| anyhow!("{} does not sign this transaction", signer.pubkey()))?;
            signatures[slot] = signer.sign_message(&message_bytes);
        }
        Ok(VersionedTransaction { signatures, message })
    }

    fn encode(transaction: &VersionedTransaction) -> Result<String> {
        Ok(B64.encode(wincode::serialize(transaction)?))
    }

    async fn estimate_fee(&self, transaction: &VersionedTransaction, mint: &Pubkey) -> Result<u64> {
        let result = self
            .call(
                "estimateTransactionFee",
                json!({
                    "transaction": Self::encode(transaction)?,
                    "fee_token": mint.to_string(),
                }),
            )
            .await?;
        result["fee_in_token"]
            .as_u64()
            .ok_or_else(|| anyhow!("estimateTransactionFee returned no fee_in_token"))
    }

    async fn sign_and_send(&self, transaction: &VersionedTransaction) -> Result<Signature> {
        let result = self
            .call("signAndSendTransaction", json!({ "transaction": Self::encode(transaction)? }))
            .await?;
        let signature = result["signature"]
            .as_str()
            .ok_or_else(|| anyhow!("signAndSendTransaction returned no signature"))?;
        Ok(Signature::from_str(signature)?)
    }
}

async fn sign_up(
    kora: &Kora,
    sponsor: &Sponsor,
    wallet: &Keypair,
    scheme: PqcScheme,
    identity: &[u8],
    signer: &VectorSigner<MemoryPqcSigner>,
) -> Result<()> {
    let Sponsor { fee_payer, payment_address, usdc } = sponsor;
    let system_pda = signer.system_address();
    let instructions = |payment: u64| {
        let mut instructions =
            vector_core::create_initialize_instructions(fee_payer, vector_scheme(scheme), identity);
        instructions.extend([
            create_associated_token_account_idempotent(
                fee_payer,
                &system_pda,
                &usdc.mint,
                &spl_token_interface::id(),
            ),
            usdc.transfer(&wallet.pubkey(), &system_pda, VECTOR_USDC_FUNDING),
            usdc.transfer(&wallet.pubkey(), payment_address, payment),
        ]);
        instructions
    };
    let blockhash = kora.blockhash().await?;
    let draft =
        Kora::transaction(fee_payer, &instructions(0), blockhash, MAX_COMPUTE_UNIT_LIMIT, &[])?;
    let fee = kora.estimate_fee(&draft, &usdc.mint).await?;
    let transaction = Kora::transaction(
        fee_payer,
        &instructions(fee),
        blockhash,
        MAX_COMPUTE_UNIT_LIMIT,
        &[wallet],
    )?;
    let signature = kora.sign_and_send(&transaction).await?;
    println!(
        "{}: signed up {} for {fee} USDC base units in {signature}",
        scheme_name(scheme),
        signer.pubkey()
    );
    Ok(())
}

async fn vector_transaction(
    signer: &VectorSigner<MemoryPqcSigner>,
    fee_payer: &Pubkey,
    instructions: &[Instruction],
    blockhash: Hash,
) -> Result<VersionedTransaction> {
    let mut transaction =
        Kora::transaction(fee_payer, instructions, blockhash, USAGE_COMPUTE_UNIT_LIMIT, &[])?;
    signer
        .modify_and_sign_transaction(&mut transaction)
        .await
        .map_err(|error| anyhow!("Vector signing failed: {error}"))?;
    Ok(transaction)
}

async fn write_memo(
    kora: &Kora,
    sponsor: &Sponsor,
    scheme: PqcScheme,
    signer: &VectorSigner<MemoryPqcSigner>,
) -> Result<()> {
    let Sponsor { fee_payer, payment_address, usdc } = sponsor;
    let system_pda = signer.system_address();
    let memo = build_memo(
        &spl_memo_interface::v3::id(),
        format!("Signed with {} through Vector, fees paid in USDC", scheme_name(scheme)).as_bytes(),
        &[&system_pda],
    );
    let instructions =
        |payment: u64| [memo.clone(), usdc.transfer(&system_pda, payment_address, payment)];
    let blockhash = kora.blockhash().await?;
    let draft = vector_transaction(signer, fee_payer, &instructions(0), blockhash).await?;
    let fee = kora.estimate_fee(&draft, &usdc.mint).await?;
    let transaction = vector_transaction(signer, fee_payer, &instructions(fee), blockhash).await?;
    let signature = kora.sign_and_send(&transaction).await?;
    println!(
        "{}: wrote a memo from {} for {fee} USDC base units in {signature}",
        scheme_name(scheme),
        signer.pubkey()
    );
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let kora = Kora {
        http: reqwest::Client::new(),
        url: std::env::var("KORA_URL").unwrap_or_else(|_| "http://localhost:8080".to_string()),
        api_key: std::env::var("KORA_API_KEY").context("KORA_API_KEY must be set")?,
    };
    let rpc = Arc::new(RpcClient::new(
        std::env::var("SOLANA_DEVNET_RPC_URL").context("SOLANA_DEVNET_RPC_URL must be set")?,
    ));
    let nonce_source: Arc<dyn VectorNonceSource> = Arc::new(DevnetNonceSource(rpc.clone()));
    let wallet_path = std::env::var("WALLET_KEYPAIR").context("WALLET_KEYPAIR must be set")?;
    let wallet = read_keypair_file(&wallet_path)
        .map_err(|e| anyhow!("cannot read the wallet keypair at {wallet_path}: {e}"))?;
    let (fee_payer, payment_address) = kora.payer_signer().await?;
    let sponsor = Sponsor { fee_payer, payment_address, usdc: kora.usdc(&rpc).await? };
    println!("Kora fee payer: {fee_payer}, paid at {payment_address}");
    println!("Wallet paying signup: {}", wallet.pubkey());

    for scheme in [PqcScheme::MlDsa44, PqcScheme::Falcon512] {
        let (key, _seed) = MemoryPqcSigner::generate(scheme);
        let identity = key.pqc_public_key();
        let signer = VectorSigner::from_config(VectorSignerConfig {
            signer: key,
            nonce_source: nonce_source.clone(),
            expiry: VectorExpiry::default(),
        })?;
        sign_up(&kora, &sponsor, &wallet, scheme, identity.as_bytes(), &signer).await?;
        write_memo(&kora, &sponsor, scheme, &signer).await?;
    }
    Ok(())
}
