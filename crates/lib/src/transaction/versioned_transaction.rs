use async_trait::async_trait;
use serde::Deserialize;
use solana_client::{
    nonblocking::rpc_client::RpcClient,
    rpc_config::{RpcSendTransactionConfig, RpcSimulateTransactionConfig},
};
use solana_commitment_config::CommitmentConfig;
use solana_keychain::{Signer, SolanaSigner};
use solana_message::{
    compiled_instruction::CompiledInstruction, v0::MessageAddressTableLookup, VersionedMessage,
};
use solana_sdk::{instruction::Instruction, pubkey::Pubkey, transaction::VersionedTransaction};
use std::{
    collections::{HashMap, HashSet},
    ops::Deref,
    sync::OnceLock,
};

use solana_transaction_status_client_types::UiTransactionEncoding;

use crate::{
    config::Config,
    error::KoraError,
    fee::fee::{FeeConfigUtil, TransactionFeeUtil},
    lighthouse::LighthouseUtil,
    plugin::{PluginExecutionContext, TransactionPluginRunner},
    sanitize_error,
    state::get_background_tasks,
    token::token::TransferHookValidationFlow,
    transaction::{
        instruction_util::IxUtils, ParsedALTInstructionData, ParsedALTInstructionType,
        ParsedBpfLoaderUpgradeableInstructionData, ParsedBpfLoaderUpgradeableInstructionType,
        ParsedLoaderV4InstructionData, ParsedLoaderV4InstructionType, ParsedSPLInstructionData,
        ParsedSPLInstructionType, ParsedSystemInstructionData, ParsedSystemInstructionType,
        Token2022SecurityInstruction, Token2022SecurityParser, TransactionUtil,
    },
    usage_limit::UsageTracker,
    validator::transaction_validator::TransactionValidator,
    CacheUtil,
};
use solana_address_lookup_table_interface::state::AddressLookupTable;

use super::retry_util::{set_signature_at, sign_with_signer_pool};

type AltCache<'a> = Option<&'a mut HashMap<Pubkey, Vec<Pubkey>>>;

fn get_or_try_init<T>(
    cell: &OnceLock<T>,
    init: impl FnOnce() -> Result<T, KoraError>,
) -> Result<&T, KoraError> {
    if let Some(value) = cell.get() {
        return Ok(value);
    }
    let value = init()?;
    Ok(cell.get_or_init(|| value))
}

/// Where an entry of `VersionedTransactionResolved::all_instructions` comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionOrigin {
    /// Listed in the message itself.
    TopLevel,
    /// A CPI under top-level `parent_index`, made by `caller_index` (`None` if unknown).
    Inner { parent_index: usize, caller_index: Option<usize> },
}

/// The open calls of one top-level instruction, as `(stack height, all_instructions index)`.
struct CallStack(Vec<(u32, usize)>);

impl CallStack {
    fn new(top_level_index: usize) -> Self {
        Self(vec![(1, top_level_index)])
    }

    /// Records the next inner instruction and returns its direct caller, if known.
    fn enter(&mut self, stack_height: Option<u32>, index: usize) -> Option<usize> {
        // Heights are unreliable from here, so later instructions get no caller.
        let Some(height) = stack_height.filter(|height| *height >= 2) else {
            self.0.clear();
            return None;
        };
        while self.0.last().is_some_and(|(open, _)| *open >= height) {
            self.0.pop();
        }
        let caller =
            self.0.last().filter(|(open, _)| *open == height - 1).map(|(_, caller)| *caller);
        self.0.push((height, index));
        caller
    }
}

/// A fully resolved transaction with lookup tables and inner instructions resolved
pub struct VersionedTransactionResolved {
    pub transaction: VersionedTransaction,

    // Includes lookup table addresses
    pub all_account_keys: Vec<Pubkey>,

    // Includes all instructions, including inner instructions
    all_instructions: Vec<Instruction>,

    // One entry per `all_instructions` entry; only `new` and `push_inner_instruction` write either
    instruction_origins: Vec<InstructionOrigin>,

    // Parsed instructions by type
    parsed_system_instructions:
        OnceLock<HashMap<ParsedSystemInstructionType, Vec<ParsedSystemInstructionData>>>,

    // Parsed SPL instructions by type
    parsed_spl_instructions:
        OnceLock<HashMap<ParsedSPLInstructionType, Vec<ParsedSPLInstructionData>>>,

    // Parsed ALT instructions by type
    parsed_alt_instructions:
        OnceLock<HashMap<ParsedALTInstructionType, Vec<ParsedALTInstructionData>>>,

    // Parsed Loader-v4 instructions by type
    parsed_loader_v4_instructions:
        OnceLock<HashMap<ParsedLoaderV4InstructionType, Vec<ParsedLoaderV4InstructionData>>>,

    // Parsed BPF Loader Upgradeable (loader-v3) instructions by type
    parsed_bpf_loader_upgradeable_instructions: OnceLock<
        HashMap<
            ParsedBpfLoaderUpgradeableInstructionType,
            Vec<ParsedBpfLoaderUpgradeableInstructionData>,
        >,
    >,

    parsed_token2022_security_instructions: OnceLock<Vec<Token2022SecurityInstruction>>,

    fee_payer_outflow: Option<(Pubkey, (i128, u64))>,
    // The transaction is mutable. Only reuse a successful simulation for that exact message.
    simulated_fee: Option<(VersionedMessage, u64)>,
}

impl Deref for VersionedTransactionResolved {
    type Target = VersionedTransaction;

    fn deref(&self) -> &Self::Target {
        &self.transaction
    }
}

/// The transaction lifecycle milestone `signAndSendTransaction` waits for before
/// responding, ordered by increasing assurance: `Signed` < `Sent` < `Confirmed`.
///
/// All modes share the immediate sign-and-send validation flow (`will_send = true`)
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RespondAfter {
    /// Wait for on-chain confirmation at `confirmed` commitment (default).
    #[default]
    Confirmed,
    /// Wait only until the RPC node accepts the transaction; no confirmation wait.
    Sent,
    /// Return as soon as signing completes and broadcast in the background. Broadcast
    /// failures are logged server-side, not returned to the caller.
    Signed,
}

#[async_trait]
pub trait VersionedTransactionOps {
    fn encode_b64_transaction(&self) -> Result<String, KoraError>;
    fn signer_pubkeys(&self) -> &[Pubkey];
    fn verified_signers(&self) -> HashSet<Pubkey>;
    fn find_signer_position(&self, signer_pubkey: &Pubkey) -> Result<usize, KoraError>;

    /// Returns the signed transaction, its base64 encoding, and whether a Lighthouse
    /// assertion was appended to the message before signing.
    async fn sign_transaction(
        &mut self,
        config: &Config,
        signer: &std::sync::Arc<Signer>,
        rpc_client: &RpcClient,
        will_send: bool,
        user_id: Option<&str>,
    ) -> Result<(VersionedTransaction, String, bool), KoraError>;
    async fn sign_and_send_transaction(
        &mut self,
        config: &Config,
        signer: &std::sync::Arc<Signer>,
        rpc_client: &std::sync::Arc<RpcClient>,
        respond_after: RespondAfter,
        user_id: Option<&str>,
    ) -> Result<(String, String), KoraError>;
}

impl VersionedTransactionResolved {
    pub(crate) fn require_verified_signatures_except(
        &self,
        fee_payer: &Pubkey,
    ) -> Result<(), KoraError> {
        let verified_signers = self.verified_signers();
        if self
            .signer_pubkeys()
            .iter()
            .any(|key| key != fee_payer && !verified_signers.contains(key))
        {
            return Err(KoraError::InvalidTransaction(
                "Transaction is missing or has invalid required signatures".to_string(),
            ));
        }
        Ok(())
    }

    pub async fn from_transaction(
        transaction: &VersionedTransaction,
        config: &Config,
        rpc_client: &RpcClient,
        sig_verify: bool,
        alt_cache: AltCache<'_>,
    ) -> Result<Self, KoraError> {
        let resolved_addresses = match &transaction.message {
            VersionedMessage::Legacy(_) => {
                // Legacy transactions don't have lookup tables
                vec![]
            }
            VersionedMessage::V0(v0_message) => {
                LookupTableUtil::resolve_lookup_table_addresses(
                    config,
                    rpc_client,
                    &v0_message.address_table_lookups,
                    alt_cache,
                )
                .await?
            }
            VersionedMessage::V1(_) => {
                // V1 transactions don't support lookup tables
                vec![]
            }
        };

        let mut all_account_keys = transaction.message.static_account_keys().to_vec();
        all_account_keys.extend(resolved_addresses);

        let outer_instructions =
            IxUtils::uncompile_instructions(transaction.message.instructions(), &all_account_keys)?;

        let mut resolved = Self::new(transaction.clone(), all_account_keys, outer_instructions);
        resolved.fetch_inner_instructions(rpc_client, sig_verify).await?;

        Ok(resolved)
    }

    /// Only use this is we built the transaction ourselves, because it won't do any checks for resolving LUT, etc.
    pub fn from_kora_built_transaction(
        transaction: &VersionedTransaction,
    ) -> Result<Self, KoraError> {
        let all_account_keys = transaction.message.static_account_keys().to_vec();
        let all_instructions =
            IxUtils::uncompile_instructions(transaction.message.instructions(), &all_account_keys)?;
        Ok(Self::new(transaction.clone(), all_account_keys, all_instructions))
    }

    pub(crate) fn new(
        transaction: VersionedTransaction,
        all_account_keys: Vec<Pubkey>,
        all_instructions: Vec<Instruction>,
    ) -> Self {
        Self {
            transaction,
            all_account_keys,
            instruction_origins: vec![InstructionOrigin::TopLevel; all_instructions.len()],
            all_instructions,
            parsed_system_instructions: OnceLock::new(),
            parsed_spl_instructions: OnceLock::new(),
            parsed_alt_instructions: OnceLock::new(),
            parsed_loader_v4_instructions: OnceLock::new(),
            parsed_bpf_loader_upgradeable_instructions: OnceLock::new(),
            parsed_token2022_security_instructions: OnceLock::new(),
            fee_payer_outflow: None,
            simulated_fee: None,
        }
    }

    pub(crate) fn simulated_fee(&self) -> Option<u64> {
        let (message, fee) = self.simulated_fee.as_ref()?;
        (message == &self.transaction.message).then_some(*fee)
    }

    pub(crate) fn cached_fee_payer_outflow(&self, fee_payer: &Pubkey) -> Option<(i128, u64)> {
        self.fee_payer_outflow
            .filter(|(cached_fee_payer, _)| cached_fee_payer == fee_payer)
            .map(|(_, outflow)| outflow)
    }

    pub(crate) fn cache_fee_payer_outflow(&mut self, fee_payer: Pubkey, outflow: (i128, u64)) {
        self.fee_payer_outflow = Some((fee_payer, outflow));
    }

    /// Returns the top-level instructions followed by the CPIs simulation surfaced.
    pub fn all_instructions(&self) -> &[Instruction] {
        &self.all_instructions
    }

    /// Returns each entry of `all_instructions` with its origin.
    pub(crate) fn instructions_with_origins(
        &self,
    ) -> impl Iterator<Item = (&Instruction, &InstructionOrigin)> {
        self.all_instructions.iter().zip(&self.instruction_origins)
    }

    /// Appends a CPI surfaced by simulation under the top-level instruction at `parent_index`.
    pub fn push_inner_instruction(
        &mut self,
        parent_index: usize,
        caller_index: Option<usize>,
        instruction: Instruction,
    ) -> Result<(), KoraError> {
        if self.instruction_origins.get(parent_index) != Some(&InstructionOrigin::TopLevel) {
            return Err(KoraError::InvalidTransaction(format!(
                "Inner instruction refers to top-level instruction {parent_index}, which does not exist"
            )));
        }
        self.all_instructions.push(instruction);
        self.instruction_origins.push(InstructionOrigin::Inner { parent_index, caller_index });
        Ok(())
    }

    /// Simulates the transaction and appends every CPI it surfaces to `all_instructions`.
    async fn fetch_inner_instructions(
        &mut self,
        rpc_client: &RpcClient,
        sig_verify: bool,
    ) -> Result<(), KoraError> {
        let simulation_result = rpc_client
            .simulate_transaction_with_config(
                &self.transaction,
                RpcSimulateTransactionConfig {
                    commitment: Some(rpc_client.commitment()),
                    sig_verify,
                    inner_instructions: true,
                    replace_recent_blockhash: false,
                    encoding: Some(UiTransactionEncoding::Base64),
                    accounts: None,
                    min_context_slot: None,
                },
            )
            .await
            .map_err(|e| {
                KoraError::RpcError(format!(
                    "Failed to simulate transaction: {}",
                    sanitize_error!(e)
                ))
            })?;

        if let Some(err) = simulation_result.value.err {
            return Err(KoraError::InvalidTransaction(format!(
                "Transaction simulation failed: {err}"
            )));
        }

        if simulation_result.value.replacement_blockhash.is_none() {
            self.simulated_fee =
                simulation_result.value.fee.map(|fee| (self.transaction.message.clone(), fee));
        }

        let Some(inner_instructions) = simulation_result.value.inner_instructions else {
            return Ok(());
        };

        let mut compiled_inner_instructions: Vec<CompiledInstruction> = vec![];
        let mut inner_origins: Vec<(usize, Option<usize>)> = vec![];
        // Clone so we can extend with CPI-only PDA accounts discovered
        // during inner instruction reconstruction.
        let mut extended_account_keys = self.all_account_keys.clone();
        let mut account_keys_hashmap = IxUtils::build_account_keys_hashmap(&extended_account_keys);
        let first_inner_index = self.all_instructions.len();

        for ix in &inner_instructions {
            let parent_index = ix.index as usize;
            let mut call_stack = CallStack::new(parent_index);
            for inner_ix in &ix.instructions {
                let compiled = IxUtils::reconstruct_instruction_from_ui_with_account_key_cache(
                    inner_ix,
                    &mut extended_account_keys,
                    &mut account_keys_hashmap,
                )?;
                let index = first_inner_index + compiled_inner_instructions.len();
                let caller_index = call_stack.enter(IxUtils::stack_height(inner_ix), index);
                compiled_inner_instructions.push(compiled);
                inner_origins.push((parent_index, caller_index));
            }
        }

        self.all_account_keys = extended_account_keys;
        let instructions =
            IxUtils::uncompile_instructions(&compiled_inner_instructions, &self.all_account_keys)?;
        for ((parent_index, caller_index), instruction) in
            inner_origins.into_iter().zip(instructions)
        {
            self.push_inner_instruction(parent_index, caller_index, instruction)?;
        }

        Ok(())
    }

    pub fn get_or_parse_system_instructions(
        &self,
    ) -> Result<&HashMap<ParsedSystemInstructionType, Vec<ParsedSystemInstructionData>>, KoraError>
    {
        get_or_try_init(&self.parsed_system_instructions, || {
            IxUtils::parse_system_instructions(self)
        })
    }

    pub fn get_or_parse_spl_instructions(
        &self,
    ) -> Result<&HashMap<ParsedSPLInstructionType, Vec<ParsedSPLInstructionData>>, KoraError> {
        get_or_try_init(&self.parsed_spl_instructions, || IxUtils::parse_token_instructions(self))
    }

    pub fn get_or_parse_alt_instructions(
        &self,
    ) -> Result<&HashMap<ParsedALTInstructionType, Vec<ParsedALTInstructionData>>, KoraError> {
        get_or_try_init(&self.parsed_alt_instructions, || IxUtils::parse_alt_instructions(self))
    }

    pub fn get_or_parse_loader_v4_instructions(
        &self,
    ) -> Result<
        &HashMap<ParsedLoaderV4InstructionType, Vec<ParsedLoaderV4InstructionData>>,
        KoraError,
    > {
        get_or_try_init(&self.parsed_loader_v4_instructions, || {
            IxUtils::parse_loader_v4_instructions(self)
        })
    }

    pub fn get_or_parse_bpf_loader_upgradeable_instructions(
        &self,
    ) -> Result<
        &HashMap<
            ParsedBpfLoaderUpgradeableInstructionType,
            Vec<ParsedBpfLoaderUpgradeableInstructionData>,
        >,
        KoraError,
    > {
        get_or_try_init(&self.parsed_bpf_loader_upgradeable_instructions, || {
            IxUtils::parse_bpf_loader_upgradeable_instructions(self)
        })
    }

    pub fn get_or_parse_token2022_security_instructions(
        &self,
    ) -> Result<&Vec<Token2022SecurityInstruction>, KoraError> {
        get_or_try_init(&self.parsed_token2022_security_instructions, || {
            Token2022SecurityParser::parse(&self.all_instructions)
        })
    }
}

#[async_trait]
impl VersionedTransactionOps for VersionedTransactionResolved {
    fn encode_b64_transaction(&self) -> Result<String, KoraError> {
        TransactionUtil::encode_versioned_transaction(&self.transaction)
    }

    fn signer_pubkeys(&self) -> &[Pubkey] {
        let num_required_signatures =
            self.transaction.message.header().num_required_signatures as usize;
        &self.transaction.message.static_account_keys()[..num_required_signatures]
    }

    fn verified_signers(&self) -> HashSet<Pubkey> {
        let message_bytes = self.transaction.message.serialize();

        self.transaction
            .signatures
            .iter()
            .zip(self.signer_pubkeys().iter())
            .filter_map(|(signature, pubkey)| {
                signature.verify(pubkey.as_ref(), &message_bytes).then_some(*pubkey)
            })
            .collect()
    }

    fn find_signer_position(&self, signer_pubkey: &Pubkey) -> Result<usize, KoraError> {
        self.signer_pubkeys().iter().position(|key| key == signer_pubkey).ok_or_else(|| {
            KoraError::InvalidTransaction(format!(
                "Signer {signer_pubkey} not found in transaction signer keys"
            ))
        })
    }

    async fn sign_transaction(
        &mut self,
        config: &Config,
        selected_signer: &std::sync::Arc<Signer>,
        rpc_client: &RpcClient,
        will_send: bool,
        user_id: Option<&str>,
    ) -> Result<(VersionedTransaction, String, bool), KoraError> {
        let fee_payer = selected_signer.pubkey();
        let validator = TransactionValidator::new(config, fee_payer)?;

        validator.validate_transaction(config, self, rpc_client).await?;

        if will_send {
            self.require_verified_signatures_except(&fee_payer)?;
        }

        let plugin_context = if will_send {
            PluginExecutionContext::SignAndSendTransaction
        } else {
            PluginExecutionContext::SignTransaction
        };
        TransactionPluginRunner::from_config(config)
            .run(self, config, rpc_client, &fee_payer, plugin_context)
            .await?;

        let transfer_hook_validation_flow = if will_send {
            TransferHookValidationFlow::ImmediateSignAndSend
        } else {
            TransferHookValidationFlow::DelayedSigning
        };
        validator.validate_token2022_transfer_hook_signing_policies(
            config,
            self,
            transfer_hook_validation_flow,
        )?;
        let appends_lighthouse_assertion = config.kora.lighthouse.enabled && !will_send;
        let fee_calculation = FeeConfigUtil::estimate_kora_fee(
            self,
            &fee_payer,
            config.validation.is_payment_required(),
            rpc_client,
            config,
            transfer_hook_validation_flow,
            None,
            appends_lighthouse_assertion,
        )
        .await?;

        let required_lamports = fee_calculation.total_fee_lamports;

        // Strict fixed pricing must run even when the fixed quote floors to 0 lamports,
        // otherwise a sub-lamport quote would skip the strictness check and sign for free.
        TransactionValidator::validate_strict_pricing_with_fee(config, &fee_calculation)?;

        if required_lamports > 0 {
            log::info!("Payment validation: required_lamports={}", required_lamports);
            let payment_destination = config.kora.get_payment_address(&fee_payer)?;

            TransactionValidator::validate_token_payment(
                config,
                self,
                required_lamports,
                rpc_client,
                &payment_destination,
                &fee_payer,
            )
            .await?;
        }

        let mut transaction = self.transaction.clone();

        if transaction.signatures.is_empty() {
            let blockhash = rpc_client
                .get_latest_blockhash_with_commitment(CommitmentConfig::confirmed())
                .await?;
            transaction.message.set_recent_blockhash(blockhash.0);
        }

        let base_fee = TransactionFeeUtil::get_estimate_fee_resolved(rpc_client, self).await?;
        let estimated_fee = base_fee
            .checked_add(TransactionFeeUtil::get_lighthouse_assertion_fee(
                self,
                &fee_payer,
                appends_lighthouse_assertion,
            )?)
            .ok_or_else(|| KoraError::ValidationError("Estimated fee overflow".to_string()))?;
        validator.validate_lamport_fee(estimated_fee)?;

        let permitted_lamport_outflow = if appends_lighthouse_assertion {
            FeeConfigUtil::calculate_fee_payer_lamport_outflow(&fee_payer, self, rpc_client, config)
                .await?
        } else {
            0
        };
        let lighthouse_assertion_added = LighthouseUtil::add_fee_payer_assertion(
            &mut transaction,
            rpc_client,
            &fee_payer,
            estimated_fee,
            permitted_lamport_outflow,
            &config.kora.lighthouse,
            will_send,
        )
        .await?;

        UsageTracker::check_transaction_usage_limit(config, self, user_id, &fee_payer, rpc_client)
            .await?;

        let signature = sign_with_signer_pool(
            config,
            &fee_payer,
            &transaction.message.serialize(),
            "signing",
            "Signing",
        )
        .await?;

        // Find the fee payer position - don't assume it's at position 0
        let fee_payer_position = self.find_signer_position(&fee_payer)?;
        set_signature_at(&mut transaction, fee_payer_position, signature)?;

        let encoded = TransactionUtil::encode_versioned_transaction(&transaction)?;

        Ok((transaction, encoded, lighthouse_assertion_added))
    }

    async fn sign_and_send_transaction(
        &mut self,
        config: &Config,
        signer: &std::sync::Arc<Signer>,
        rpc_client: &std::sync::Arc<RpcClient>,
        respond_after: RespondAfter,
        user_id: Option<&str>,
    ) -> Result<(String, String), KoraError> {
        // Payment validation is handled in sign_transaction
        let (transaction, encoded, _lighthouse_assertion_added) =
            self.sign_transaction(config, signer, rpc_client, true, user_id).await?;

        // Validation already simulated the transaction, so the fast modes skip
        // preflight: a second simulation only delays landing and can fail
        // transiently even though the transaction is valid.
        let skip_preflight_config =
            RpcSendTransactionConfig { skip_preflight: true, ..Default::default() };

        match respond_after {
            RespondAfter::Confirmed => {
                let signature = rpc_client
                    .send_and_confirm_transaction(&transaction)
                    .await
                    .map_err(|e| KoraError::RpcError(sanitize_error!(e)))?;

                Ok((signature.to_string(), encoded))
            }
            RespondAfter::Sent => {
                let signature = rpc_client
                    .send_transaction_with_config(&transaction, skip_preflight_config)
                    .await
                    .map_err(|e| KoraError::RpcError(sanitize_error!(e)))?;

                Ok((signature.to_string(), encoded))
            }
            RespondAfter::Signed => {
                // A Solana transaction is identified by its first signature, which is
                // already present once signing completes — so the caller gets it
                // without waiting for the broadcast.
                let signature = transaction
                    .signatures
                    .first()
                    .ok_or_else(|| {
                        KoraError::InvalidTransaction(
                            "Signed transaction has no signatures".to_string(),
                        )
                    })?
                    .to_string();

                // Broadcast in the background so the response returns instantly. This
                // mode carries ZERO delivery guarantee: the response (signature +
                // signed transaction) is returned before the send is even attempted,
                // so any failure — a transient RPC error, the node dropping the
                // transaction, or the broadcast never landing on-chain — happens after
                // the caller already has a "successful" response. Failures are only
                // logged server-side, never returned. Callers who need delivery
                // assurance must use Sent or Confirmed, or rebroadcast the returned
                // signed transaction themselves and verify it landed.
                //
                // The task is registered with the global tracker so a graceful
                // shutdown drains in-flight broadcasts instead of cancelling them
                // when the runtime exits.
                let rpc_client = std::sync::Arc::clone(rpc_client);
                let log_signature = signature.clone();
                get_background_tasks().spawn(async move {
                    if let Err(e) = rpc_client
                        .send_transaction_with_config(&transaction, skip_preflight_config)
                        .await
                    {
                        log::error!(
                            "Background broadcast failed for transaction {log_signature}: {}",
                            sanitize_error!(e)
                        );
                    }
                });

                Ok((signature, encoded))
            }
        }
    }
}

pub struct LookupTableUtil {}

impl LookupTableUtil {
    /// Resolves addresses from lookup tables for V0 transactions
    pub async fn resolve_lookup_table_addresses(
        config: &Config,
        rpc_client: &RpcClient,
        lookup_table_lookups: &[MessageAddressTableLookup],
        alt_cache: AltCache<'_>,
    ) -> Result<Vec<Pubkey>, KoraError> {
        // Solana orders loaded accounts as all writable across every table, then all readonly
        // across every table. Resolving per-table would mis-order indices for multi-table
        // messages and decompile instructions against the wrong accounts.
        let mut writable_addresses = Vec::new();
        let mut readonly_addresses = Vec::new();

        if lookup_table_lookups.is_empty() {
            return Ok(writable_addresses);
        }

        let mut local = HashMap::new();
        let cache = alt_cache.unwrap_or(&mut local);

        let mut misses_set = HashSet::new();
        for lookup in lookup_table_lookups {
            if !cache.contains_key(&lookup.account_key) {
                misses_set.insert(lookup.account_key);
            }
        }
        let misses: Vec<Pubkey> = misses_set.into_iter().collect();

        if !misses.is_empty() {
            let lookup_table_accounts = CacheUtil::get_multiple_accounts(
                config, rpc_client, &misses,
            )
            .await
            .map_err(|e| {
                KoraError::RpcError(format!("Failed to fetch lookup table: {}", sanitize_error!(e)))
            })?;

            for (miss_pubkey, account) in misses.into_iter().zip(lookup_table_accounts) {
                let address_lookup_table =
                    AddressLookupTable::deserialize(&account.data).map_err(|e| {
                        KoraError::InvalidTransaction(format!(
                            "Failed to deserialize lookup table: {}",
                            sanitize_error!(e)
                        ))
                    })?;
                cache.insert(miss_pubkey, address_lookup_table.addresses.into_owned());
            }
        }

        for lookup in lookup_table_lookups {
            let addresses = cache.get(&lookup.account_key).ok_or_else(|| {
                KoraError::RpcError(format!("Failed to fetch lookup table: {}", lookup.account_key))
            })?;

            for &index in &lookup.writable_indexes {
                if let Some(address) = addresses.get(index as usize) {
                    writable_addresses.push(*address);
                } else {
                    return Err(KoraError::InvalidTransaction(format!(
                        "Lookup table index {index} out of bounds for writable addresses"
                    )));
                }
            }

            for &index in &lookup.readonly_indexes {
                if let Some(address) = addresses.get(index as usize) {
                    readonly_addresses.push(*address);
                } else {
                    return Err(KoraError::InvalidTransaction(format!(
                        "Lookup table index {index} out of bounds for readonly addresses"
                    )));
                }
            }
        }

        writable_addresses.extend(readonly_addresses);
        Ok(writable_addresses)
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        config::{FeePayerPolicy, SplTokenConfig},
        fee::price::PriceModel,
        signer::{pool::SignerWithMetadata, SignerPool},
        state::{update_config, update_signer_pool},
        tests::{
            common::RpcMockBuilder,
            config_mock::{mock_state::setup_config_mock, ConfigMockBuilder},
            toml_mock::ConfigBuilder,
        },
        transaction::TransactionUtil,
        Config,
    };
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde_json::json;
    use serial_test::serial;
    use solana_client::rpc_request::RpcRequest;
    use std::collections::HashMap;

    use super::*;
    use solana_address_lookup_table_interface::state::LookupTableMeta;
    use solana_message::{compiled_instruction::CompiledInstruction, v0, v1, Message};
    use solana_sdk::{
        account::Account,
        hash::Hash,
        instruction::{AccountMeta, Instruction},
        signature::Keypair,
        signer::Signer,
    };

    fn setup_test_config() -> Config {
        ConfigBuilder::new()
            .with_programs(vec![])
            .with_tokens(vec![])
            .with_spl_paid_tokens(SplTokenConfig::Allowlist(vec![]))
            .with_free_price()
            .with_cache_config(None, false, 60, 30) // Disable cache for tests
            .build_config()
            .expect("Failed to build test config")
    }

    #[test]
    fn test_encode_transaction_b64() {
        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let tx = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let resolved = VersionedTransactionResolved::from_kora_built_transaction(&tx).unwrap();
        let encoded = resolved.encode_b64_transaction().unwrap();
        assert!(!encoded.is_empty());
        assert!(encoded
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '+' || c == '/' || c == '='));
    }

    #[test]
    fn test_encode_decode_b64_transaction() {
        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let tx = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let resolved = VersionedTransactionResolved::from_kora_built_transaction(&tx).unwrap();
        let encoded = resolved.encode_b64_transaction().unwrap();
        let decoded = TransactionUtil::decode_b64_transaction(&encoded).unwrap();

        assert_eq!(tx, decoded);
    }

    #[test]
    fn test_find_signer_position_success() {
        let keypair = Keypair::new();
        let program_id = Pubkey::new_unique();
        let instruction = Instruction::new_with_bytes(
            program_id,
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let position = transaction.find_signer_position(&keypair.pubkey()).unwrap();
        assert_eq!(position, 0); // Fee payer is typically at position 0
    }

    #[test]
    fn test_find_signer_position_success_v0() {
        let keypair = Keypair::new();
        let program_id = Pubkey::new_unique();
        let other_account = Pubkey::new_unique();

        let v0_message = v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 2,
            },
            account_keys: vec![keypair.pubkey(), other_account, program_id],
            recent_blockhash: Hash::default(),
            instructions: vec![CompiledInstruction {
                program_id_index: 2,
                accounts: vec![0, 1],
                data: vec![1, 2, 3],
            }],
            address_table_lookups: vec![],
        };
        let message = VersionedMessage::V0(v0_message);
        let transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let position = transaction.find_signer_position(&keypair.pubkey()).unwrap();
        assert_eq!(position, 0);

        let other_position = transaction.find_signer_position(&other_account);
        assert!(matches!(other_position, Err(KoraError::InvalidTransaction(_))));
    }

    #[test]
    fn test_find_signer_position_middle_of_accounts() {
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let program_id = Pubkey::new_unique();

        let v0_message = v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 3,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![keypair1.pubkey(), keypair2.pubkey(), keypair3.pubkey(), program_id],
            recent_blockhash: Hash::default(),
            instructions: vec![CompiledInstruction {
                program_id_index: 3,
                accounts: vec![0, 1, 2],
                data: vec![1, 2, 3],
            }],
            address_table_lookups: vec![],
        };
        let message = VersionedMessage::V0(v0_message);
        let transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        assert_eq!(transaction.find_signer_position(&keypair1.pubkey()).unwrap(), 0);
        assert_eq!(transaction.find_signer_position(&keypair2.pubkey()).unwrap(), 1);
        assert_eq!(transaction.find_signer_position(&keypair3.pubkey()).unwrap(), 2);
    }

    #[test]
    fn test_signer_pubkeys_returns_only_required_signers() {
        let keypair1 = Keypair::new();
        let keypair2 = Keypair::new();
        let keypair3 = Keypair::new();
        let program_id = Pubkey::new_unique();

        let v0_message = v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 3,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![keypair1.pubkey(), keypair2.pubkey(), keypair3.pubkey(), program_id],
            recent_blockhash: Hash::default(),
            instructions: vec![CompiledInstruction {
                program_id_index: 3,
                accounts: vec![0, 1, 2],
                data: vec![1, 2, 3],
            }],
            address_table_lookups: vec![],
        };
        let message = VersionedMessage::V0(v0_message);
        let transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        assert_eq!(
            transaction.signer_pubkeys(),
            &[keypair1.pubkey(), keypair2.pubkey(), keypair3.pubkey()]
        );
    }

    #[test]
    fn test_require_verified_signatures_rejects_forged_or_missing_co_signer() {
        let fee_payer = Keypair::new();
        let co_signer = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new_readonly(co_signer.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&fee_payer.pubkey())));
        let resolve = |co_signature: solana_sdk::signature::Signature| {
            let mut transaction =
                TransactionUtil::new_unsigned_versioned_transaction(message.clone());
            transaction.signatures[1] = co_signature;
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap()
        };

        let unsigned = TransactionUtil::new_unsigned_versioned_transaction(message.clone());
        let valid = resolve(co_signer.sign_message(&unsigned.message.serialize()));
        assert!(valid.require_verified_signatures_except(&fee_payer.pubkey()).is_ok());

        for co_signature in [
            solana_sdk::signature::Signature::from([0xA5; 64]),
            solana_sdk::signature::Signature::default(),
        ] {
            let err = resolve(co_signature)
                .require_verified_signatures_except(&fee_payer.pubkey())
                .expect_err("unverifiable co-signer slot must be rejected");
            assert!(
                err.to_string().contains("missing or has invalid required signatures"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn test_verified_signers_excludes_unsigned_signer_slots() {
        let fee_payer = Keypair::new();
        let other_signer = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new_readonly(other_signer.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&fee_payer.pubkey())));
        let mut transaction = TransactionUtil::new_unsigned_versioned_transaction(message);
        let message_bytes = transaction.message.serialize();
        let fee_payer_position = transaction
            .message
            .static_account_keys()
            .iter()
            .position(|key| key == &fee_payer.pubkey())
            .unwrap();
        transaction.signatures[fee_payer_position] = fee_payer.sign_message(&message_bytes);

        let resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();
        let verified_signers = resolved.verified_signers();

        assert_eq!(resolved.signer_pubkeys(), &[fee_payer.pubkey(), other_signer.pubkey()]);
        assert!(verified_signers.contains(&fee_payer.pubkey()));
        assert!(!verified_signers.contains(&other_signer.pubkey()));
    }

    #[test]
    fn test_find_signer_position_not_found() {
        let keypair = Keypair::new();
        let missing_keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let result = transaction.find_signer_position(&missing_keypair.pubkey());
        assert!(matches!(result, Err(KoraError::InvalidTransaction(_))));

        if let Err(KoraError::InvalidTransaction(msg)) = result {
            assert!(msg.contains(&missing_keypair.pubkey().to_string()));
            assert!(msg.contains("not found in transaction signer keys"));
        }
    }

    #[test]
    fn test_find_signer_position_empty_account_keys() {
        let v0_message = v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 0,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 0,
            },
            account_keys: vec![],
            recent_blockhash: Hash::default(),
            instructions: vec![],
            address_table_lookups: vec![],
        };
        let message = VersionedMessage::V0(v0_message);
        let transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let search_key = Pubkey::new_unique();

        let result = transaction.find_signer_position(&search_key);
        assert!(matches!(result, Err(KoraError::InvalidTransaction(_))));
    }

    #[test]
    fn test_from_kora_built_transaction() {
        let keypair = Keypair::new();
        let program_id = Pubkey::new_unique();
        let instruction = Instruction::new_with_bytes(
            program_id,
            &[1, 2, 3, 4],
            vec![
                AccountMeta::new(keypair.pubkey(), true),
                AccountMeta::new_readonly(Pubkey::new_unique(), false),
            ],
        );
        let message = VersionedMessage::Legacy(Message::new(
            std::slice::from_ref(&instruction),
            Some(&keypair.pubkey()),
        ));
        let transaction = VersionedTransaction::try_new(message.clone(), &[&keypair]).unwrap();

        let resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();

        assert_eq!(resolved.transaction, transaction);
        assert_eq!(resolved.all_account_keys, transaction.message.static_account_keys());
        assert_eq!(resolved.all_instructions.len(), 1);

        // Compares individual fields, not the whole Instruction, since uncompile_instructions
        // recomputes signer status rather than preserving the original struct.
        let resolved_instruction = &resolved.all_instructions[0];
        assert_eq!(resolved_instruction.program_id, instruction.program_id);
        assert_eq!(resolved_instruction.data, instruction.data);
        assert_eq!(resolved_instruction.accounts.len(), instruction.accounts.len());

        assert!(resolved.parsed_system_instructions.get().is_none());
        assert!(resolved.parsed_spl_instructions.get().is_none());
        assert!(resolved.parsed_alt_instructions.get().is_none());
    }

    #[test]
    fn test_from_kora_built_transaction_v0() {
        let keypair = Keypair::new();
        let program_id = Pubkey::new_unique();
        let other_account = Pubkey::new_unique();

        let v0_message = v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 2,
            },
            account_keys: vec![keypair.pubkey(), other_account, program_id],
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index: 2,
                accounts: vec![0, 1],
                data: vec![1, 2, 3],
            }],
            address_table_lookups: vec![],
        };
        let message = VersionedMessage::V0(v0_message);
        let transaction = VersionedTransaction::try_new(message.clone(), &[&keypair]).unwrap();

        let resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();

        assert_eq!(resolved.transaction, transaction);
        assert_eq!(resolved.all_account_keys, vec![keypair.pubkey(), other_account, program_id]);
        assert_eq!(resolved.all_instructions.len(), 1);
        assert_eq!(resolved.all_instructions[0].program_id, program_id);
        assert_eq!(resolved.all_instructions[0].accounts.len(), 2);
        assert_eq!(resolved.all_instructions[0].data, vec![1, 2, 3]);
    }

    #[test]
    fn test_from_kora_built_transaction_v1() {
        let keypair = Keypair::new();
        let program_id = Pubkey::new_unique();
        let other_account = Pubkey::new_unique();

        let v1_message = v1::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 2,
            },
            config: v1::TransactionConfig::empty(),
            lifetime_specifier: Hash::new_unique(),
            account_keys: vec![keypair.pubkey(), other_account, program_id],
            instructions: vec![CompiledInstruction {
                program_id_index: 2,
                accounts: vec![0, 1],
                data: vec![1, 2, 3],
            }],
        };
        let message = VersionedMessage::V1(v1_message);
        let transaction = VersionedTransaction::try_new(message.clone(), &[&keypair]).unwrap();

        let resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();

        assert_eq!(resolved.transaction, transaction);
        assert_eq!(resolved.all_account_keys, vec![keypair.pubkey(), other_account, program_id]);
        assert_eq!(resolved.all_instructions.len(), 1);
        assert_eq!(resolved.all_instructions[0].program_id, program_id);
        assert_eq!(resolved.all_instructions[0].accounts.len(), 2);
        assert_eq!(resolved.all_instructions[0].data, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn test_simulation_fee_is_reused_only_for_the_same_message() {
        let config = setup_test_config();
        let tx = crate::tests::transaction_mock::create_mock_transaction();
        let rpc = RpcMockBuilder::new()
            .with_custom_mock(
                RpcRequest::SimulateTransaction,
                json!({
                    "context": {"slot": 1}, "value": {"err": null, "fee": 5000}
                }),
            )
            .with_fee_estimate(7300)
            .build();
        let mut resolved =
            VersionedTransactionResolved::from_transaction(&tx, &config, &rpc, false, None)
                .await
                .unwrap();
        for _ in 0..2 {
            assert_eq!(
                TransactionFeeUtil::get_estimate_fee_resolved(&rpc, &resolved).await.unwrap(),
                5000
            );
        }
        resolved.transaction.message.set_recent_blockhash(Hash::new_unique());
        assert_eq!(
            TransactionFeeUtil::get_estimate_fee_resolved(&rpc, &resolved).await.unwrap(),
            7300
        );
        resolved.transaction.message = tx.message;
        let VersionedMessage::Legacy(msg) = &mut resolved.transaction.message else {
            unreachable!()
        };
        msg.instructions[0].data.push(0);
        assert!(resolved.simulated_fee().is_none());
    }

    #[tokio::test]
    async fn test_simulation_fee_fallback_checks_missing_fee_replacement_and_priority() {
        let config = setup_test_config();
        let tx = crate::tests::transaction_mock::create_mock_v1_transaction(
            v1::TransactionConfig::empty().with_priority_fee(1000),
        );
        let replacement =
            json!({"blockhash":Hash::new_unique().to_string(),"lastValidBlockHeight":100});
        for (value, expected) in [
            (json!({"err":null}), 7000),
            (json!({"err":null,"fee":null}), 7000),
            (json!({"err":null,"fee":0}), 7000),
            (json!({"err":null,"fee":5999}), 7000),
            (json!({"err":null,"fee":6000,"replacementBlockhash":replacement}), 7000),
            (json!({"err":null,"fee":6000,"innerInstructions":[]}), 6000),
        ] {
            let rpc = RpcMockBuilder::new()
                .with_custom_mock(
                    RpcRequest::SimulateTransaction,
                    json!({"context":{"slot":1},"value":value}),
                )
                .with_fee_estimate(7000)
                .build();
            let resolved =
                VersionedTransactionResolved::from_transaction(&tx, &config, &rpc, false, None)
                    .await
                    .unwrap();
            assert_eq!(
                TransactionFeeUtil::get_estimate_fee_resolved(&rpc, &resolved).await.unwrap(),
                expected
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_sign_transaction_uses_simulated_fee_under_max_allowed_lamports() {
        const SIMULATED_FEE: u64 = 5000;
        const RPC_FEE: u64 = 7300;
        const MAX_ALLOWED_LAMPORTS: u64 = 6000;

        let fee_payer = Keypair::new();
        let fee_payer_pubkey = fee_payer.pubkey();
        let instruction = solana_system_interface::instruction::transfer(
            &fee_payer_pubkey,
            &Pubkey::new_unique(),
            1,
        );
        let message = Message::new(&[instruction], Some(&fee_payer_pubkey));
        let tx =
            TransactionUtil::new_unsigned_versioned_transaction(VersionedMessage::Legacy(message));

        let mut fee_payer_policy = FeePayerPolicy::default();
        fee_payer_policy.system.allow_transfer = true;
        let config = ConfigMockBuilder::new()
            .with_usage_limit_enabled(false)
            .with_cache_enabled(false)
            .with_price_model(PriceModel::Free)
            .with_fee_payer_policy(fee_payer_policy)
            .with_max_allowed_lamports(MAX_ALLOWED_LAMPORTS)
            .build();

        let signer = std::sync::Arc::new(
            solana_keychain::Signer::from_memory(&fee_payer.to_base58_string()).unwrap(),
        );
        let pool = SignerPool::new(vec![SignerWithMetadata::new(
            "fee_reuse_test_signer".to_string(),
            std::sync::Arc::clone(&signer),
            1,
        )]);
        let _mock_config = setup_config_mock(config.clone());
        update_config(config.clone()).unwrap();
        update_signer_pool(pool).unwrap();
        crate::tests::common::setup_or_get_test_usage_limiter().await.unwrap();

        let rpc = RpcMockBuilder::new()
            .with_custom_mock(
                RpcRequest::SimulateTransaction,
                json!({
                    "context": {"slot": 1},
                    "value": {
                        "err": null,
                        "fee": SIMULATED_FEE,
                        "innerInstructions": []
                    }
                }),
            )
            .with_fee_estimate(RPC_FEE)
            .build();

        let mut resolved =
            VersionedTransactionResolved::from_transaction(&tx, &config, &rpc, false, None)
                .await
                .unwrap();
        let result = resolved.sign_transaction(&config, &signer, &rpc, false, None).await;

        assert!(
            result.is_ok(),
            "sign_transaction must use the simulated fee under the cap, got {:?}",
            result.err()
        );
    }

    #[tokio::test]
    async fn test_simulation_fee_does_not_override_a_simulation_error() {
        let rpc = RpcMockBuilder::new()
            .with_custom_mock(
                RpcRequest::SimulateTransaction,
                json!({
                    "context": {"slot": 1}, "value": {"err":"BlockhashNotFound", "fee":5000}
                }),
            )
            .build();
        let result = VersionedTransactionResolved::from_transaction(
            &crate::tests::transaction_mock::create_mock_transaction(),
            &setup_test_config(),
            &rpc,
            false,
            None,
        )
        .await;
        assert!(matches!(result, Err(KoraError::InvalidTransaction(_))));
    }

    #[tokio::test]
    async fn test_from_transaction_legacy() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message = VersionedMessage::Legacy(Message::new(
            std::slice::from_ref(&instruction),
            Some(&keypair.pubkey()),
        ));
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let mut mocks = HashMap::new();
        mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": null,
                    "logs": [],
                    "accounts": null,
                    "unitsConsumed": 1000,
                    "innerInstructions": []
                }
            }),
        );
        let rpc_client = RpcMockBuilder::new().with_custom_mocks(mocks).build();

        let resolved = VersionedTransactionResolved::from_transaction(
            &transaction,
            &config,
            &rpc_client,
            true,
            None,
        )
        .await
        .unwrap();

        assert_eq!(resolved.transaction, transaction);
        assert_eq!(resolved.all_account_keys, transaction.message.static_account_keys());
        // Only the outer instruction: the mock reports no inner instructions.
        assert_eq!(resolved.all_instructions.len(), 1);

        // Compares individual fields, not the whole Instruction, since uncompile_instructions
        // recomputes signer status rather than preserving the original struct.
        let resolved_instruction = &resolved.all_instructions[0];
        assert_eq!(resolved_instruction.program_id, instruction.program_id);
        assert_eq!(resolved_instruction.data, instruction.data);
        assert_eq!(resolved_instruction.accounts.len(), instruction.accounts.len());
        assert_eq!(resolved_instruction.accounts[0].pubkey, instruction.accounts[0].pubkey);
        assert_eq!(
            resolved_instruction.accounts[0].is_writable,
            instruction.accounts[0].is_writable
        );
    }

    #[tokio::test]
    async fn test_from_transaction_v0_with_lookup_tables() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let keypair = Keypair::new();
        let program_id = Pubkey::new_unique();
        let lookup_table_account = Pubkey::new_unique();
        let resolved_address = Pubkey::new_unique();

        let lookup_table = AddressLookupTable {
            meta: LookupTableMeta {
                deactivation_slot: u64::MAX,
                last_extended_slot: 0,
                last_extended_slot_start_index: 0,
                authority: Some(Pubkey::new_unique()),
                _padding: 0,
            },
            addresses: vec![resolved_address].into(),
        };

        let v0_message = v0::Message {
            header: solana_message::MessageHeader {
                num_required_signatures: 1,
                num_readonly_signed_accounts: 0,
                num_readonly_unsigned_accounts: 1,
            },
            account_keys: vec![keypair.pubkey(), program_id],
            recent_blockhash: Hash::new_unique(),
            instructions: vec![CompiledInstruction {
                program_id_index: 1,
                accounts: vec![0, 2], // Index 2 comes from lookup table
                data: vec![42],
            }],
            address_table_lookups: vec![solana_message::v0::MessageAddressTableLookup {
                account_key: lookup_table_account,
                writable_indexes: vec![0],
                readonly_indexes: vec![],
            }],
        };

        let message = VersionedMessage::V0(v0_message);
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let mut mocks = HashMap::new();
        let serialized_data = lookup_table.serialize_for_tests().unwrap();
        let encoded_data = STANDARD.encode(&serialized_data);

        mocks.insert(
            RpcRequest::GetMultipleAccounts,
            json!({
                "context": { "slot": 1 },
                "value": [
                    {
                        "data": [encoded_data, "base64"],
                        "executable": false,
                        "lamports": 0,
                        "owner": "AddressLookupTab1e1111111111111111111111111".to_string(),
                        "rentEpoch": 0
                    }
                ]
            }),
        );

        mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": null,
                    "logs": [],
                    "accounts": null,
                    "unitsConsumed": 1000,
                    "innerInstructions": []
                }
            }),
        );

        let rpc_client = RpcMockBuilder::new().with_custom_mocks(mocks).build();

        let resolved = VersionedTransactionResolved::from_transaction(
            &transaction,
            &config,
            &rpc_client,
            true,
            None,
        )
        .await
        .unwrap();

        assert_eq!(resolved.transaction, transaction);

        assert_eq!(resolved.all_account_keys.len(), 3); // keypair, program_id, resolved_address
        assert_eq!(resolved.all_account_keys[0], keypair.pubkey());
        assert_eq!(resolved.all_account_keys[1], program_id);
        assert_eq!(resolved.all_account_keys[2], resolved_address);
    }

    #[tokio::test]
    async fn test_from_transaction_simulation_failure() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let mut mocks = HashMap::new();
        mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": "InstructionError",
                    "logs": ["Some error log"],
                    "accounts": null,
                    "unitsConsumed": 0
                }
            }),
        );
        let rpc_client = RpcMockBuilder::new().with_custom_mocks(mocks).build();

        let result = VersionedTransactionResolved::from_transaction(
            &transaction,
            &config,
            &rpc_client,
            true,
            None,
        )
        .await;

        // Exact error type depends on mock implementation: RpcError (mock deserialization) or
        // InvalidTransaction (simulation logic).
        assert!(result.is_err());

        match result {
            Err(KoraError::RpcError(msg)) => {
                assert!(msg.contains("Failed to simulate transaction"));
            }
            Err(KoraError::InvalidTransaction(msg)) => {
                assert!(msg.contains("inner instructions fetching failed"));
            }
            _ => panic!("Expected RpcError or InvalidTransaction"),
        }
    }

    #[tokio::test]
    async fn test_fetch_inner_instructions_with_inner_instructions() {
        let config = setup_test_config();
        let _m = setup_config_mock(config);

        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let inner_instruction_data = bs58::encode(&[10, 20, 30]).into_string();
        let mut mocks = HashMap::new();
        mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": null,
                    "logs": [],
                    "accounts": null,
                    "unitsConsumed": 1000,
                    "innerInstructions": [
                        {
                            "index": 0,
                            "instructions": [
                                {
                                    "programIdIndex": 1,
                                    "accounts": [0],
                                    "data": inner_instruction_data
                                }
                            ]
                        }
                    ]
                }
            }),
        );
        let rpc_client = RpcMockBuilder::new().with_custom_mocks(mocks).build();

        let mut resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();
        resolved.fetch_inner_instructions(&rpc_client, true).await.unwrap();

        assert_eq!(resolved.all_instructions.len(), 2);
        assert_eq!(resolved.all_instructions[1].data, vec![10, 20, 30]);
        assert_eq!(
            resolved.instruction_origins,
            vec![
                InstructionOrigin::TopLevel,
                InstructionOrigin::Inner { parent_index: 0, caller_index: None }
            ]
        );
    }

    /// Returns the caller recorded for each simulated inner instruction, given its stack height.
    async fn inner_callers(stack_heights: &[Option<u32>]) -> Vec<Option<usize>> {
        let config = setup_test_config();
        let _m = setup_config_mock(config);

        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let data = bs58::encode(&[1]).into_string();
        let instructions: Vec<_> = stack_heights
            .iter()
            .map(|height| {
                json!({ "programIdIndex": 1, "accounts": [0], "data": data, "stackHeight": height })
            })
            .collect();
        let mut mocks = HashMap::new();
        mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": null,
                    "logs": [],
                    "accounts": null,
                    "unitsConsumed": 1000,
                    "innerInstructions": [{ "index": 0, "instructions": instructions }]
                }
            }),
        );
        let rpc_client = RpcMockBuilder::new().with_custom_mocks(mocks).build();

        let mut resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();
        resolved.fetch_inner_instructions(&rpc_client, true).await.unwrap();

        resolved.instruction_origins[1..]
            .iter()
            .map(|origin| match origin {
                InstructionOrigin::Inner { parent_index: 0, caller_index } => *caller_index,
                other => panic!("unexpected origin {other:?}"),
            })
            .collect()
    }

    #[tokio::test]
    async fn test_fetch_inner_instructions_records_direct_callers() {
        // top(0) -> A(1) -> create(2), then top(0) -> B(3) -> create(4)
        assert_eq!(
            inner_callers(&[Some(2), Some(3), Some(2), Some(3)]).await,
            vec![Some(0), Some(1), Some(0), Some(3)]
        );
    }

    #[tokio::test]
    async fn test_fetch_inner_instructions_height_gap_has_no_caller() {
        assert_eq!(inner_callers(&[Some(2), Some(4)]).await, vec![Some(0), None]);
    }

    #[tokio::test]
    async fn test_fetch_inner_instructions_missing_height_drops_later_callers() {
        assert_eq!(
            inner_callers(&[Some(2), None, Some(3), Some(2)]).await,
            vec![Some(0), None, None, None]
        );
    }

    #[tokio::test]
    async fn test_fetch_inner_instructions_rejects_parent_index_out_of_range() {
        let config = setup_test_config();
        let _m = setup_config_mock(config);

        let keypair = Keypair::new();
        let instruction = Instruction::new_with_bytes(
            Pubkey::new_unique(),
            &[1, 2, 3],
            vec![AccountMeta::new(keypair.pubkey(), true)],
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let mut mocks = HashMap::new();
        mocks.insert(
            RpcRequest::SimulateTransaction,
            json!({
                "context": { "slot": 1 },
                "value": {
                    "err": null,
                    "logs": [],
                    "accounts": null,
                    "unitsConsumed": 1000,
                    "innerInstructions": [
                        {
                            "index": 1,
                            "instructions": [
                                {
                                    "programIdIndex": 1,
                                    "accounts": [0],
                                    "data": bs58::encode(&[10, 20, 30]).into_string()
                                }
                            ]
                        }
                    ]
                }
            }),
        );
        let rpc_client = RpcMockBuilder::new().with_custom_mocks(mocks).build();

        let mut resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();
        let err = resolved.fetch_inner_instructions(&rpc_client, true).await.unwrap_err();
        assert!(
            err.to_string().contains("top-level instruction 1, which does not exist"),
            "unexpected error: {err}"
        );
        assert_eq!(resolved.all_instructions.len(), 1);
    }

    #[tokio::test]
    async fn test_get_or_parse_system_instructions() {
        let config = setup_test_config();
        let _m = setup_config_mock(config);

        let keypair = Keypair::new();
        let recipient = Pubkey::new_unique();

        let instruction =
            solana_system_interface::instruction::transfer(&keypair.pubkey(), &recipient, 1000000);
        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&keypair.pubkey())));
        let transaction = VersionedTransaction::try_new(message, &[&keypair]).unwrap();

        let resolved =
            VersionedTransactionResolved::from_kora_built_transaction(&transaction).unwrap();

        let parsed1_len = {
            let parsed1 = resolved.get_or_parse_system_instructions().unwrap();
            assert!(!parsed1.is_empty());
            parsed1.len()
        };

        let parsed2 = resolved.get_or_parse_system_instructions().unwrap();
        assert_eq!(parsed1_len, parsed2.len());

        assert!(
            parsed2.contains_key(&crate::transaction::ParsedSystemInstructionType::SystemTransfer)
        );
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let lookup_account_key = Pubkey::new_unique();
        let address1 = Pubkey::new_unique();
        let address2 = Pubkey::new_unique();
        let address3 = Pubkey::new_unique();

        let lookup_table = AddressLookupTable {
            meta: LookupTableMeta {
                deactivation_slot: u64::MAX,
                last_extended_slot: 0,
                last_extended_slot_start_index: 0,
                authority: Some(Pubkey::new_unique()),
                _padding: 0,
            },
            addresses: vec![address1, address2, address3].into(),
        };

        let serialized_data = lookup_table.serialize_for_tests().unwrap();

        let rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(Account {
                data: serialized_data,
                executable: false,
                lamports: 0,
                owner: Pubkey::new_unique(),
                rent_epoch: 0,
            })])
            .build();

        let lookups = vec![solana_message::v0::MessageAddressTableLookup {
            account_key: lookup_account_key,
            writable_indexes: vec![0, 2], // address1, address3
            readonly_indexes: vec![1],    // address2
        }];

        let resolved_addresses =
            LookupTableUtil::resolve_lookup_table_addresses(&config, &rpc_client, &lookups, None)
                .await
                .unwrap();

        assert_eq!(resolved_addresses.len(), 3);
        assert_eq!(resolved_addresses[0], address1);
        assert_eq!(resolved_addresses[1], address3);
        assert_eq!(resolved_addresses[2], address2);
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses_multi_table_canonical_ordering() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let kora_ata = Pubkey::new_unique();
        let attacker_ata = Pubkey::new_unique();
        let earlier_table = Pubkey::new_unique();
        let later_table = Pubkey::new_unique();

        let mut alt_cache: HashMap<Pubkey, Vec<Pubkey>> = HashMap::new();
        alt_cache.insert(earlier_table, vec![kora_ata]);
        alt_cache.insert(later_table, vec![attacker_ata]);

        let rpc_client = RpcMockBuilder::new().build();

        // Kora's ATA is readonly in the earlier table; the attacker ATA is writable in the later
        // table. Solana loads all writable across tables before all readonly, so the canonical
        // order is [attacker_ata, kora_ata] regardless of table position.
        let lookups = vec![
            solana_message::v0::MessageAddressTableLookup {
                account_key: earlier_table,
                writable_indexes: vec![],
                readonly_indexes: vec![0],
            },
            solana_message::v0::MessageAddressTableLookup {
                account_key: later_table,
                writable_indexes: vec![0],
                readonly_indexes: vec![],
            },
        ];

        let resolved = LookupTableUtil::resolve_lookup_table_addresses(
            &config,
            &rpc_client,
            &lookups,
            Some(&mut alt_cache),
        )
        .await
        .unwrap();

        assert_eq!(resolved, vec![attacker_ata, kora_ata]);
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses_empty() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let rpc_client = RpcMockBuilder::new().with_multiple_accounts_info(vec![]).build();
        let lookups = vec![];

        let resolved_addresses =
            LookupTableUtil::resolve_lookup_table_addresses(&config, &rpc_client, &lookups, None)
                .await
                .unwrap();

        assert_eq!(resolved_addresses.len(), 0);
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses_account_not_found() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let rpc_client = RpcMockBuilder::new().with_multiple_accounts_info(vec![None]).build();
        let lookups = vec![solana_message::v0::MessageAddressTableLookup {
            account_key: Pubkey::new_unique(),
            writable_indexes: vec![0],
            readonly_indexes: vec![],
        }];

        let result =
            LookupTableUtil::resolve_lookup_table_addresses(&config, &rpc_client, &lookups, None)
                .await;
        assert!(matches!(result, Err(KoraError::RpcError(_))));

        if let Err(KoraError::RpcError(msg)) = result {
            assert!(msg.contains("Failed to fetch lookup table"));
        }
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses_invalid_index() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let lookup_account_key = Pubkey::new_unique();
        let address1 = Pubkey::new_unique();

        let lookup_table = AddressLookupTable {
            meta: LookupTableMeta {
                deactivation_slot: u64::MAX,
                last_extended_slot: 0,
                last_extended_slot_start_index: 0,
                authority: Some(Pubkey::new_unique()),
                _padding: 0,
            },
            addresses: vec![address1].into(), // Only 1 address, index 0
        };

        let serialized_data = lookup_table.serialize_for_tests().unwrap();
        let rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(Account {
                data: serialized_data,
                executable: false,
                lamports: 0,
                owner: Pubkey::new_unique(),
                rent_epoch: 0,
            })])
            .build();

        let lookups = vec![solana_message::v0::MessageAddressTableLookup {
            account_key: lookup_account_key,
            writable_indexes: vec![1], // Invalid index
            readonly_indexes: vec![],
        }];

        let result =
            LookupTableUtil::resolve_lookup_table_addresses(&config, &rpc_client, &lookups, None)
                .await;
        assert!(matches!(result, Err(KoraError::InvalidTransaction(_))));

        if let Err(KoraError::InvalidTransaction(msg)) = result {
            assert!(msg.contains("index 1 out of bounds"));
            assert!(msg.contains("writable addresses"));
        }
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses_invalid_readonly_index() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let lookup_account_key = Pubkey::new_unique();
        let address1 = Pubkey::new_unique();

        let lookup_table = AddressLookupTable {
            meta: LookupTableMeta {
                deactivation_slot: u64::MAX,
                last_extended_slot: 0,
                last_extended_slot_start_index: 0,
                authority: Some(Pubkey::new_unique()),
                _padding: 0,
            },
            addresses: vec![address1].into(),
        };

        let serialized_data = lookup_table.serialize_for_tests().unwrap();
        let rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(Account {
                data: serialized_data,
                executable: false,
                lamports: 0,
                owner: Pubkey::new_unique(),
                rent_epoch: 0,
            })])
            .build();

        let lookups = vec![solana_message::v0::MessageAddressTableLookup {
            account_key: lookup_account_key,
            writable_indexes: vec![],
            readonly_indexes: vec![5], // Invalid index
        }];

        let result =
            LookupTableUtil::resolve_lookup_table_addresses(&config, &rpc_client, &lookups, None)
                .await;
        assert!(matches!(result, Err(KoraError::InvalidTransaction(_))));

        if let Err(KoraError::InvalidTransaction(msg)) = result {
            assert!(msg.contains("index 5 out of bounds"));
            assert!(msg.contains("readonly addresses"));
        }
    }

    #[tokio::test]
    async fn test_resolve_lookup_table_addresses_reuses_cache() {
        let config = setup_test_config();
        let _m = setup_config_mock(config.clone());

        let lookup_account_key = Pubkey::new_unique();
        let address1 = Pubkey::new_unique();
        let address2 = Pubkey::new_unique();

        let mut alt_cache: HashMap<Pubkey, Vec<Pubkey>> = HashMap::new();
        alt_cache.insert(lookup_account_key, vec![address1, address2]);

        // Mock builder with no get_multiple_accounts mocked. If it hits RPC, it will fail/panic.
        let rpc_client = RpcMockBuilder::new().build();

        let lookups = vec![
            solana_message::v0::MessageAddressTableLookup {
                account_key: lookup_account_key,
                writable_indexes: vec![0],
                readonly_indexes: vec![],
            },
            solana_message::v0::MessageAddressTableLookup {
                account_key: lookup_account_key,
                writable_indexes: vec![],
                readonly_indexes: vec![1],
            },
        ];

        let resolved_addresses = LookupTableUtil::resolve_lookup_table_addresses(
            &config,
            &rpc_client,
            &lookups,
            Some(&mut alt_cache),
        )
        .await
        .unwrap();

        assert_eq!(resolved_addresses.len(), 2);
        assert_eq!(resolved_addresses[0], address1);
        assert_eq!(resolved_addresses[1], address2);
    }
}
