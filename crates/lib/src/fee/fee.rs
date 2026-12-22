use std::{collections::HashMap, str::FromStr};

use crate::{
    cache::RequestAccounts,
    config::Config,
    constant::{ESTIMATED_LAMPORTS_FOR_PAYMENT_INSTRUCTION, LAMPORTS_PER_SIGNATURE},
    error::KoraError,
    fee::price::PriceModel,
    lighthouse::LighthouseUtil,
    sanitize_error,
    token::{
        spl_token_2022::Token2022Mint,
        token::{TokenType, TokenUtil, TransferHookValidationFlow},
    },
    transaction::{VersionedTransactionOps, VersionedTransactionResolved},
};
use solana_sdk::instruction::Instruction;

use borsh::BorshDeserialize;
use solana_client::{nonblocking::rpc_client::RpcClient, rpc_client::SerializableMessage};
use solana_compute_budget::compute_budget_limits::{
    ComputeBudgetLimits, DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT,
    MAX_BUILTIN_ALLOCATION_COMPUTE_UNIT_LIMIT, MAX_COMPUTE_UNIT_LIMIT,
};
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_message::VersionedMessage;
use solana_sdk::pubkey::Pubkey;

mod outflow;

#[derive(Debug, Clone)]
pub struct TotalFeeCalculation {
    pub total_fee_lamports: u64,
    pub base_fee: u64,
    pub kora_signature_fee: u64,
    pub fee_payer_outflow: i128,
    pub payment_instruction_fee: u64,
    pub transfer_fee_amount: u64,
}

impl TotalFeeCalculation {
    pub fn new(
        total_fee_lamports: u64,
        base_fee: u64,
        kora_signature_fee: u64,
        fee_payer_outflow: i128,
        payment_instruction_fee: u64,
        transfer_fee_amount: u64,
    ) -> Self {
        Self {
            total_fee_lamports,
            base_fee,
            kora_signature_fee,
            fee_payer_outflow,
            payment_instruction_fee,
            transfer_fee_amount,
        }
    }

    pub fn new_fixed(total_fee_lamports: u64) -> Self {
        Self {
            total_fee_lamports,
            base_fee: 0,
            kora_signature_fee: 0,
            fee_payer_outflow: 0,
            payment_instruction_fee: 0,
            transfer_fee_amount: 0,
        }
    }

    pub fn get_total_fee_lamports(&self) -> Result<u64, KoraError> {
        let sum = (self.base_fee as i128)
            .checked_add(self.kora_signature_fee as i128)
            .and_then(|sum| sum.checked_add(self.fee_payer_outflow))
            .and_then(|sum| sum.checked_add(self.payment_instruction_fee as i128))
            .and_then(|sum| sum.checked_add(self.transfer_fee_amount as i128))
            .ok_or_else(|| {
                log::error!("Fee calculation overflow: base_fee={}, kora_signature_fee={}, fee_payer_outflow={}, payment_instruction_fee={}, transfer_fee_amount={}",
                    self.base_fee, self.kora_signature_fee, self.fee_payer_outflow, self.payment_instruction_fee, self.transfer_fee_amount);
                KoraError::ValidationError("Fee calculation overflow".to_string())
            })?;
        u64::try_from(sum.max(0)).map_err(|_| {
            log::error!("Fee calculation exceeds u64 range: {sum}");
            KoraError::ValidationError("Fee calculation exceeds u64 range".to_string())
        })
    }
}

pub struct FeeConfigUtil {}

impl FeeConfigUtil {
    fn is_fee_payer_in_signers(
        transaction: &VersionedTransactionResolved,
        fee_payer: &Pubkey,
    ) -> Result<bool, KoraError> {
        Ok(transaction.signer_pubkeys().contains(fee_payer))
    }

    /// Analyze payment instructions in transaction
    /// Returns (has_payment, total_transfer_fees)
    async fn analyze_payment_instructions(
        config: &Config,
        resolved_transaction: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        fee_payer: &Pubkey,
        bundle_instructions: Option<&[Instruction]>,
    ) -> Result<(bool, u64), KoraError> {
        let payment_destination = config.kora.get_payment_address(fee_payer)?;
        let mut has_payment = false;
        let mut total_transfer_fees = 0u64;

        let transfers = TokenUtil::find_kora_token_transfers(
            config,
            resolved_transaction,
            rpc_client,
            &payment_destination,
            fee_payer,
            bundle_instructions,
        )
        .await?;

        let mut amounts_by_mint: HashMap<Pubkey, Vec<u64>> = HashMap::new();
        let mut mints = Vec::new();
        for transfer in transfers.into_iter().filter(|t| t.is_inflow) {
            has_payment = true;
            if transfer.is_2022 {
                amounts_by_mint
                    .entry(transfer.mint)
                    .or_insert_with(|| {
                        mints.push(transfer.mint);
                        Vec::new()
                    })
                    .push(transfer.amount);
            }
        }

        let request = &resolved_transaction.request_accounts;
        let accounts = request.fetch(config, rpc_client, &mints).await?;
        for mint in mints {
            let mint_account = accounts.require(&mint)?;
            let token_program = TokenType::get_token_program_from_owner(&mint_account.owner)?;
            let mint_state = token_program.unpack_mint(&mint, &mint_account.data)?;
            let Some(token2022_mint) = mint_state.as_any().downcast_ref::<Token2022Mint>() else {
                continue;
            };

            // Fees round and cap per transfer, even for the same mint.
            for &amount in &amounts_by_mint[&mint] {
                let fee =
                    TokenUtil::payment_transfer_fee(token2022_mint, amount, request, rpc_client)
                        .await?;
                total_transfer_fees = total_transfer_fees.checked_add(fee).ok_or_else(|| {
                    log::error!("Transfer fee accumulation overflow: total={total_transfer_fees}, new_fee={fee}");
                    KoraError::ValidationError("Transfer fee accumulation overflow".to_string())
                })?;
            }
        }

        Ok((has_payment, total_transfer_fees))
    }

    async fn estimate_transaction_fee(
        transaction: &mut VersionedTransactionResolved,
        fee_payer: &Pubkey,
        is_payment_required: bool,
        rpc_client: &RpcClient,
        config: &Config,
        bundle_instructions: Option<&[Instruction]>,
        appends_lighthouse_assertion: bool,
    ) -> Result<TotalFeeCalculation, KoraError> {
        // Get base transaction fee using resolved transaction to handle lookup tables
        let base_fee = TransactionFeeUtil::get_estimate_fee_resolved(rpc_client, transaction)
            .await?
            .checked_add(TransactionFeeUtil::get_lighthouse_assertion_fee(
                transaction,
                fee_payer,
                appends_lighthouse_assertion,
            )?)
            .ok_or_else(|| KoraError::ValidationError("Base fee overflow".to_string()))?;

        // If the Kora signer is not included in the signers, add LAMPORTS_PER_SIGNATURE
        let mut kora_signature_fee = 0u64;
        if !FeeConfigUtil::is_fee_payer_in_signers(transaction, fee_payer)? {
            kora_signature_fee = LAMPORTS_PER_SIGNATURE;
        }

        let fee_payer_outflow =
            FeeConfigUtil::calculate_fee_payer_outflow(fee_payer, transaction, rpc_client, config)
                .await?;

        let (has_payment, transfer_fee_config_amount) =
            FeeConfigUtil::analyze_payment_instructions(
                config,
                transaction,
                rpc_client,
                fee_payer,
                bundle_instructions,
            )
            .await?;

        // Add estimated instruction fee if payment is required but not present in the tx
        let fee_for_payment_instruction = if is_payment_required && !has_payment {
            ESTIMATED_LAMPORTS_FOR_PAYMENT_INSTRUCTION
        } else {
            0
        };

        let mut fee_calculation = TotalFeeCalculation::new(
            0,
            base_fee,
            kora_signature_fee,
            fee_payer_outflow,
            fee_for_payment_instruction,
            transfer_fee_config_amount,
        );
        fee_calculation.total_fee_lamports = fee_calculation.get_total_fee_lamports()?;
        Ok(fee_calculation)
    }

    /// Main entry point for fee calculation with Kora's price model applied
    #[allow(clippy::too_many_arguments)]
    pub async fn estimate_kora_fee(
        transaction: &mut VersionedTransactionResolved,
        fee_payer: &Pubkey,
        is_payment_required: bool,
        rpc_client: &RpcClient,
        config: &Config,
        transfer_hook_validation_flow: TransferHookValidationFlow,
        bundle_instructions: Option<&[Instruction]>,
        appends_lighthouse_assertion: bool,
    ) -> Result<TotalFeeCalculation, KoraError> {
        // Always validate Token2022 transfer-hook mutability before pricing logic so
        // both free and paid modes enforce the same transfer-hook security guard.
        TokenUtil::validate_token2022_transfer_hooks_in_transaction(
            config,
            transaction,
            rpc_client,
            transfer_hook_validation_flow,
        )
        .await?;
        TokenUtil::validate_fee_payer_token2022_transfer_mints(
            config,
            transaction,
            rpc_client,
            fee_payer,
        )
        .await?;

        match &config.validation.price.model {
            PriceModel::Free => Ok(TotalFeeCalculation::new_fixed(0)),
            PriceModel::Fixed { strict, .. } => {
                let fixed_fee_lamports = config
                    .validation
                    .price
                    .fixed_lamports_with_accounts(rpc_client, config, &transaction.request_accounts)
                    .await?;

                if *strict {
                    let fee_calculation = Self::estimate_transaction_fee(
                        transaction,
                        fee_payer,
                        is_payment_required,
                        rpc_client,
                        config,
                        bundle_instructions,
                        appends_lighthouse_assertion,
                    )
                    .await?;

                    Ok(TotalFeeCalculation {
                        total_fee_lamports: fixed_fee_lamports,
                        ..fee_calculation
                    })
                } else {
                    Ok(TotalFeeCalculation::new_fixed(fixed_fee_lamports))
                }
            }
            PriceModel::Margin { .. } => {
                let fee_calculation = Self::estimate_transaction_fee(
                    transaction,
                    fee_payer,
                    is_payment_required,
                    rpc_client,
                    config,
                    bundle_instructions,
                    appends_lighthouse_assertion,
                )
                .await?;

                let total_fee_lamports = config
                    .validation
                    .price
                    .get_required_lamports_with_margin(fee_calculation.total_fee_lamports)
                    .await?;

                Ok(TotalFeeCalculation { total_fee_lamports, ..fee_calculation })
            }
        }
    }

    /// Calculate the fee in a specific token if provided
    pub async fn calculate_fee_in_token(
        fee_in_lamports: u64,
        fee_token: Option<&str>,
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<Option<u64>, KoraError> {
        Self::calculate_fee_in_token_with_accounts(
            fee_in_lamports,
            fee_token,
            rpc_client,
            config,
            &RequestAccounts::default(),
        )
        .await
    }

    pub(crate) async fn calculate_fee_in_token_with_accounts(
        fee_in_lamports: u64,
        fee_token: Option<&str>,
        rpc_client: &RpcClient,
        config: &Config,
        accounts: &RequestAccounts,
    ) -> Result<Option<u64>, KoraError> {
        if let Some(fee_token) = fee_token {
            let token_mint = Pubkey::from_str(fee_token).map_err(|_| {
                KoraError::InvalidTransaction("Invalid fee token mint address".to_string())
            })?;

            let validation_config = &config.validation;

            if !validation_config.supports_token(fee_token) {
                return Err(KoraError::InvalidRequest(format!(
                    "Token {fee_token} is not supported"
                )));
            }

            let fee_value_in_token = TokenUtil::lamports_to_token_with_accounts(
                fee_in_lamports,
                &token_mint,
                rpc_client,
                config,
                accounts,
            )
            .await?;

            Ok(Some(fee_value_in_token))
        } else {
            Ok(None)
        }
    }
}

pub struct TransactionFeeUtil {}

/// Adapter for `getFeeForMessage` until the rpc-client ships a `SerializableMessage`
/// impl for `v1::Message`.
struct V1FeeMessage<'a>(&'a solana_message::v1::Message);

impl SerializableMessage for V1FeeMessage<'_> {
    fn serialize(&self) -> Vec<u8> {
        self.0.serialize()
    }
}

struct ComputeBudgetRequest {
    compute_unit_price: u64,
    compute_unit_limit: Option<u32>,
    default_compute_unit_limit: u32,
}

impl TransactionFeeUtil {
    pub async fn get_estimate_fee(
        rpc_client: &RpcClient,
        message: &VersionedMessage,
    ) -> Result<u64, KoraError> {
        match message {
            VersionedMessage::Legacy(message) => rpc_client.get_fee_for_message(message).await,
            VersionedMessage::V0(message) => rpc_client.get_fee_for_message(message).await,
            VersionedMessage::V1(message) => {
                rpc_client.get_fee_for_message(&V1FeeMessage(message)).await
            }
        }
        .map_err(|e| KoraError::RpcError(sanitize_error!(e)))
    }

    /// Get fee estimate for a resolved transaction, handling V0 transactions with lookup tables
    pub async fn get_estimate_fee_resolved(
        rpc_client: &RpcClient,
        resolved_transaction: &VersionedTransactionResolved,
    ) -> Result<u64, KoraError> {
        Self::get_estimate_fee(rpc_client, &resolved_transaction.transaction.message).await
    }

    /// Priority fee in lamports the transaction requests: the config field for V1,
    /// ComputeBudget price times limit for legacy/V0.
    ///
    /// When no SetComputeUnitLimit is present the runtime derives a default limit per
    /// instruction, charging a builtin less than a program. Deriving it here would take the
    /// cluster's feature set, so every instruction is billed at the higher per-instruction
    /// default instead: an upper bound on the runtime's own default, so the cap can only
    /// over-reject, never under.
    ///
    /// `account_keys` must be the resolved key list: the runtime resolves program
    /// ids against lookup-table loaded keys too.
    pub fn get_requested_priority_fee(message: &VersionedMessage, account_keys: &[Pubkey]) -> u64 {
        if let VersionedMessage::V1(v1_message) = message {
            return v1_message.config.priority_fee.unwrap_or(0);
        }
        Self::compute_budget_request(message, account_keys).map_or(0, |request| {
            Self::prioritization_fee(
                request.compute_unit_price,
                request
                    .compute_unit_limit
                    .unwrap_or(request.default_compute_unit_limit)
                    .min(MAX_COMPUTE_UNIT_LIMIT),
            )
        })
    }

    /// Priority fee the Lighthouse assertion adds when it is appended after pricing: without a
    /// SetComputeUnitLimit, the assertion instruction raises the runtime's default limit by up
    /// to one per-instruction default. The estimated default may already sit at the cap while
    /// the runtime's lower builtin allocation does not, so the full increase is charged.
    pub fn get_lighthouse_assertion_fee(
        resolved_transaction: &VersionedTransactionResolved,
        fee_payer: &Pubkey,
        appends_assertion: bool,
    ) -> Result<u64, KoraError> {
        let message = &resolved_transaction.transaction.message;
        if !appends_assertion || matches!(message, VersionedMessage::V1(_)) {
            return Ok(0);
        }
        let Some(request) =
            Self::compute_budget_request(message, &resolved_transaction.all_account_keys)
                .filter(|request| request.compute_unit_limit.is_none())
        else {
            return Ok(0);
        };
        if !LighthouseUtil::assertion_fits(&resolved_transaction.transaction, fee_payer)? {
            return Ok(0);
        }
        Ok(Self::prioritization_fee(
            request.compute_unit_price,
            DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT,
        ))
    }

    fn compute_budget_request(
        message: &VersionedMessage,
        account_keys: &[Pubkey],
    ) -> Option<ComputeBudgetRequest> {
        let compute_budget_program_id = solana_compute_budget_interface::id();
        let mut compute_unit_price: Option<u64> = None;
        let mut compute_unit_limit: Option<u32> = None;
        let mut non_compute_budget_instructions: u32 = 0;
        let mut compute_budget_instructions: u32 = 0;
        for instruction in message.instructions() {
            if account_keys.get(instruction.program_id_index as usize)
                != Some(&compute_budget_program_id)
            {
                non_compute_budget_instructions = non_compute_budget_instructions.saturating_add(1);
                continue;
            }
            compute_budget_instructions = compute_budget_instructions.saturating_add(1);
            // The runtime ignores trailing bytes here, so a strict parse would miss a price or
            // limit that still takes effect on-chain.
            match ComputeBudgetInstruction::deserialize(&mut instruction.data.as_slice()) {
                Ok(ComputeBudgetInstruction::SetComputeUnitPrice(micro_lamports)) => {
                    compute_unit_price.get_or_insert(micro_lamports);
                }
                Ok(ComputeBudgetInstruction::SetComputeUnitLimit(units)) => {
                    compute_unit_limit.get_or_insert(units);
                }
                _ => {}
            }
        }

        let compute_unit_price = compute_unit_price.filter(|price| *price > 0)?;
        let default_compute_unit_limit = non_compute_budget_instructions
            .saturating_mul(DEFAULT_INSTRUCTION_COMPUTE_UNIT_LIMIT)
            .saturating_add(
                compute_budget_instructions
                    .saturating_mul(MAX_BUILTIN_ALLOCATION_COMPUTE_UNIT_LIMIT),
            );
        Some(ComputeBudgetRequest {
            compute_unit_price,
            compute_unit_limit,
            default_compute_unit_limit,
        })
    }

    fn prioritization_fee(compute_unit_price: u64, compute_unit_limit: u32) -> u64 {
        ComputeBudgetLimits { compute_unit_price, compute_unit_limit, ..Default::default() }
            .get_prioritization_fee()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{LighthouseConfig, SplTokenConfig, TransferHookPolicy},
        constant::{ESTIMATED_LAMPORTS_FOR_PAYMENT_INSTRUCTION, LAMPORTS_PER_SIGNATURE},
        fee::{
            fee::{FeeConfigUtil, TransactionFeeUtil},
            price::{PriceConfig, PriceModel},
        },
        tests::{
            account_mock::{AccountMockBuilder, MintAccountMockBuilder, TokenAccountMockBuilder},
            common::{
                create_mock_rpc_client_with_account, create_mock_token_account,
                setup_or_get_test_config, setup_or_get_test_signer,
            },
            config_mock::{mock_state::get_config, ConfigMockBuilder},
            rpc_mock::RpcMockBuilder,
            transaction_mock::{
                create_legacy_message, create_v0_message_with_alt_loaded_program, create_v1_message,
            },
        },
        transaction::TransactionUtil,
    };
    use solana_address_lookup_table_interface::{
        instruction as alt_instruction, program::ID as ADDRESS_LOOKUP_TABLE_PROGRAM_ID,
    };
    use solana_message::{v0, v1, Message, VersionedMessage};
    use solana_sdk::{
        account::Account,
        hash::Hash,
        instruction::{AccountMeta, Instruction},
        pubkey::Pubkey,
        signature::{Keypair, Signer},
    };
    use solana_system_interface::{
        instruction::{
            authorize_nonce_account, create_account, create_account_with_seed, transfer,
            transfer_with_seed, withdraw_nonce_account,
        },
        program::ID as SYSTEM_PROGRAM_ID,
    };
    use spl_associated_token_account_interface::address::get_associated_token_address;
    use spl_token_2022_interface::extension::ExtensionType;

    fn create_token2022_transfer_checked_resolved_transaction(
        owner: &Pubkey,
        source: &Pubkey,
        destination: &Pubkey,
        mint: &Pubkey,
    ) -> crate::transaction::VersionedTransactionResolved {
        let transfer_ix = spl_token_2022_interface::instruction::transfer_checked(
            &spl_token_2022_interface::id(),
            source,
            mint,
            destination,
            owner,
            &[],
            1,
            6,
        )
        .unwrap();

        let message = VersionedMessage::Legacy(Message::new(&[transfer_ix], Some(owner)));
        TransactionUtil::new_unsigned_versioned_transaction_resolved(message)
            .expect("failed to build resolved transaction")
    }

    fn create_token2022_transfer_checked_with_fee_resolved_transaction(
        owner: &Pubkey,
        source: &Pubkey,
        destination: &Pubkey,
        mint: &Pubkey,
    ) -> crate::transaction::VersionedTransactionResolved {
        let transfer_ix =
            spl_token_2022_interface::extension::transfer_fee::instruction::transfer_checked_with_fee(
                &spl_token_2022_interface::id(),
                source,
                mint,
                destination,
                owner,
                &[],
                1,
                6,
                0,
            )
            .unwrap();

        let message = VersionedMessage::Legacy(Message::new(&[transfer_ix], Some(owner)));
        TransactionUtil::new_unsigned_versioned_transaction_resolved(message)
            .expect("failed to build resolved transaction")
    }

    fn create_alt_close_resolved_transaction(
        fee_payer: &Pubkey,
        lookup_table_authority: &Pubkey,
        lookup_table_account: &Pubkey,
        recipient: &Pubkey,
    ) -> crate::transaction::VersionedTransactionResolved {
        let close_ix = alt_instruction::close_lookup_table(
            *lookup_table_account,
            *lookup_table_authority,
            *recipient,
        );
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(fee_payer)));
        TransactionUtil::new_unsigned_versioned_transaction_resolved(message)
            .expect("failed to build ALT close transaction")
    }

    async fn estimate_free_fee_with_mutable_transfer_hook(
        transfer_hook_policy: TransferHookPolicy,
        transfer_hook_validation_flow: TransferHookValidationFlow,
        use_transfer_fee_extension: bool,
        mint_in_allowed_tokens: bool,
    ) -> Result<TotalFeeCalculation, KoraError> {
        let owner = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let destination = Pubkey::new_unique();
        let mint = Pubkey::new_unique();

        let mut config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        config.validation.price = PriceConfig { model: PriceModel::Free };
        config.validation.token_2022.transfer_hook_policy = transfer_hook_policy;
        if mint_in_allowed_tokens {
            config.validation.allowed_tokens.push(mint.to_string());
        }
        let _lock =
            ConfigMockBuilder::new().with_validation(config.validation.clone()).build_and_setup();

        let mut resolved_tx = if use_transfer_fee_extension {
            create_token2022_transfer_checked_with_fee_resolved_transaction(
                &owner,
                &source,
                &destination,
                &mint,
            )
        } else {
            create_token2022_transfer_checked_resolved_transaction(
                &owner,
                &source,
                &destination,
                &mint,
            )
        };

        let mint_account = MintAccountMockBuilder::new()
            .with_decimals(6)
            .with_extension(spl_token_2022_interface::extension::ExtensionType::TransferHook)
            .with_transfer_hook_authority(Some(Pubkey::new_unique()))
            .with_transfer_hook_program_id(Some(Pubkey::new_unique()))
            .build_token2022();
        let rpc_client = RpcMockBuilder::new().build_with_sequential_accounts(vec![&mint_account]);

        let config = get_config().unwrap();
        FeeConfigUtil::estimate_kora_fee(
            &mut resolved_tx,
            &owner,
            config.validation.is_payment_required(),
            &rpc_client,
            &config,
            transfer_hook_validation_flow,
            None,
            false,
        )
        .await
    }

    #[test]
    fn test_total_fee_rejects_sum_above_u64_instead_of_wrapping_to_zero() {
        let calculation = TotalFeeCalculation::new(0, 5000, 0, 0, 0, u64::MAX - 4999);
        assert!(calculation.get_total_fee_lamports().is_err());
    }

    #[test]
    fn test_total_fee_accepts_sum_at_u64_max() {
        let calculation = TotalFeeCalculation::new(0, 5000, 0, 0, 0, u64::MAX - 5000);
        assert_eq!(calculation.get_total_fee_lamports().unwrap(), u64::MAX);
    }

    #[cfg(not(feature = "unsafe-debug"))]
    #[tokio::test]
    async fn test_get_estimate_fee_redacts_provider_url_credentials() {
        let rpc_client =
            RpcClient::new("http://127.0.0.1:1/PATHSECRET?api-key=QUERYSECRET".to_string());
        let message = VersionedMessage::Legacy(Message::default());

        let err = TransactionFeeUtil::get_estimate_fee(&rpc_client, &message)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("127.0.0.1:1"), "transport error should name the host: {err}");
        assert!(!err.contains("PATHSECRET"));
        assert!(!err.contains("QUERYSECRET"));
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_rejects_mutable_transfer_hook_authority() {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::DenyMutableForDelayedSigning,
            TransferHookValidationFlow::DelayedSigning,
            false,
            true,
        )
        .await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Mutable transfer-hook authority found on mint account"));
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_allows_mutable_transfer_hook_authority_for_immediate_sign_and_send(
    ) {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::DenyMutableForDelayedSigning,
            TransferHookValidationFlow::ImmediateSignAndSend,
            false,
            true,
        )
        .await;

        assert!(result.is_ok());
        let calculation = result.unwrap();
        assert_eq!(calculation.total_fee_lamports, 0);
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_rejects_mutable_transfer_hook_authority_when_policy_is_deny_all(
    ) {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::DenyAll,
            TransferHookValidationFlow::ImmediateSignAndSend,
            false,
            true,
        )
        .await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Mutable transfer-hook authority found on mint account"));
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_allows_mutable_transfer_hook_authority_when_policy_is_allow_all(
    ) {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::AllowAll,
            TransferHookValidationFlow::DelayedSigning,
            false,
            true,
        )
        .await;

        assert!(result.is_ok());
        let calculation = result.unwrap();
        assert_eq!(calculation.total_fee_lamports, 0);
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_rejects_mutable_transfer_hook_on_unlisted_mint_when_policy_is_allow_all(
    ) {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::AllowAll,
            TransferHookValidationFlow::DelayedSigning,
            false,
            false,
        )
        .await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Mutable transfer-hook authority found on mint account"));
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_rejects_mutable_transfer_hook_on_unlisted_mint_for_immediate_sign_and_send(
    ) {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::DenyMutableForDelayedSigning,
            TransferHookValidationFlow::ImmediateSignAndSend,
            false,
            false,
        )
        .await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Mutable transfer-hook authority found on mint account"));
    }

    async fn estimate_free_fee_with_allow_all_hook_policy(
        allowed_mints: &[Pubkey],
        instructions: &[Instruction],
        owner: &Pubkey,
        rpc_accounts: Vec<&Account>,
    ) -> Result<TotalFeeCalculation, KoraError> {
        let mut config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        config.validation.price = PriceConfig { model: PriceModel::Free };
        config.validation.token_2022.transfer_hook_policy = TransferHookPolicy::AllowAll;
        config.validation.allowed_tokens.extend(allowed_mints.iter().map(Pubkey::to_string));
        let _lock =
            ConfigMockBuilder::new().with_validation(config.validation.clone()).build_and_setup();

        let message = VersionedMessage::Legacy(Message::new(instructions, Some(owner)));
        let mut resolved_tx = TransactionUtil::new_unsigned_versioned_transaction_resolved(message)
            .expect("failed to build resolved transaction");
        let rpc_client = RpcMockBuilder::new().build_with_sequential_accounts(rpc_accounts);

        let config = get_config().unwrap();
        FeeConfigUtil::estimate_kora_fee(
            &mut resolved_tx,
            owner,
            config.validation.is_payment_required(),
            &rpc_client,
            &config,
            TransferHookValidationFlow::DelayedSigning,
            None,
            false,
        )
        .await
    }

    fn mutable_transfer_hook_mint_account() -> Account {
        MintAccountMockBuilder::new()
            .with_decimals(6)
            .with_extension(spl_token_2022_interface::extension::ExtensionType::TransferHook)
            .with_transfer_hook_authority(Some(Pubkey::new_unique()))
            .with_transfer_hook_program_id(Some(Pubkey::new_unique()))
            .build_token2022()
    }

    fn token2022_transfer_checked(owner: &Pubkey, mint: &Pubkey) -> Instruction {
        spl_token_2022_interface::instruction::transfer_checked(
            &spl_token_2022_interface::id(),
            &Pubkey::new_unique(),
            mint,
            &Pubkey::new_unique(),
            owner,
            &[],
            1,
            6,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_allow_all_exemption_is_per_mint() {
        let owner = Pubkey::new_unique();
        let listed_mint = Pubkey::new_unique();
        let unlisted_mint = Pubkey::new_unique();
        let unlisted_mint_account = mutable_transfer_hook_mint_account();

        let result = estimate_free_fee_with_allow_all_hook_policy(
            &[listed_mint],
            &[
                token2022_transfer_checked(&owner, &listed_mint),
                token2022_transfer_checked(&owner, &unlisted_mint),
            ],
            &owner,
            vec![&unlisted_mint_account],
        )
        .await;

        let msg = result.expect_err("unlisted mutable-hook mint must be rejected").to_string();
        assert!(msg.contains(&format!(
            "Mutable transfer-hook authority found on mint account {unlisted_mint}"
        )));
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_allow_all_resolves_legacy_transfer_mint_for_exemption() {
        for listed in [true, false] {
            let owner = Pubkey::new_unique();
            let mint = Pubkey::new_unique();
            let source = Pubkey::new_unique();
            let source_account = TokenAccountMockBuilder::new()
                .with_mint(&mint)
                .with_owner(&owner)
                .build_token2022();
            let mint_account = mutable_transfer_hook_mint_account();

            #[allow(deprecated)]
            let transfer_ix = spl_token_2022_interface::instruction::transfer(
                &spl_token_2022_interface::id(),
                &source,
                &Pubkey::new_unique(),
                &owner,
                &[],
                1,
            )
            .unwrap();

            let allowed_mints = if listed { vec![mint] } else { vec![] };
            let result = estimate_free_fee_with_allow_all_hook_policy(
                &allowed_mints,
                &[transfer_ix],
                &owner,
                vec![&source_account, &mint_account],
            )
            .await;

            if listed {
                assert!(result.is_ok(), "listed legacy-transfer mint must be exempt");
            } else {
                let msg = result.expect_err("unlisted legacy-transfer mint must be rejected");
                assert!(msg.to_string().contains("Mutable transfer-hook authority found"));
            }
        }
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_allow_all_allows_unlisted_mint_without_transfer_hook() {
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let mint_account = MintAccountMockBuilder::new().with_decimals(6).build_token2022();

        let result = estimate_free_fee_with_allow_all_hook_policy(
            &[],
            &[token2022_transfer_checked(&owner, &mint)],
            &owner,
            vec![&mint_account],
        )
        .await;

        assert!(result.is_ok(), "unlisted mint without a hook must pass");
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_allows_immutable_transfer_hook_authority() {
        let mut config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        config.validation.price = PriceConfig { model: PriceModel::Free };
        let _lock =
            ConfigMockBuilder::new().with_validation(config.validation.clone()).build_and_setup();

        let owner = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let destination = Pubkey::new_unique();
        let mint = Pubkey::new_unique();

        let transfer_ix = spl_token_2022_interface::instruction::transfer_checked(
            &spl_token_2022_interface::id(),
            &source,
            &mint,
            &destination,
            &owner,
            &[],
            1,
            6,
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[transfer_ix], Some(&owner)));
        let mut resolved_tx = TransactionUtil::new_unsigned_versioned_transaction_resolved(message)
            .expect("failed to build resolved transaction");

        let mint_account = MintAccountMockBuilder::new()
            .with_decimals(6)
            .with_extension(spl_token_2022_interface::extension::ExtensionType::TransferHook)
            .with_transfer_hook_authority(None)
            .with_transfer_hook_program_id(Some(Pubkey::new_unique()))
            .build_token2022();
        let rpc_client = RpcMockBuilder::new().build_with_sequential_accounts(vec![&mint_account]);

        let config = get_config().unwrap();
        let result = FeeConfigUtil::estimate_kora_fee(
            &mut resolved_tx,
            &owner,
            config.validation.is_payment_required(),
            &rpc_client,
            &config,
            TransferHookValidationFlow::DelayedSigning,
            None,
            false,
        )
        .await;

        assert!(result.is_ok());
        let calculation = result.unwrap();
        assert_eq!(calculation.total_fee_lamports, 0);
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_free_rejects_mutable_transfer_hook_authority_for_transfer_checked_with_fee(
    ) {
        let result = estimate_free_fee_with_mutable_transfer_hook(
            TransferHookPolicy::DenyMutableForDelayedSigning,
            TransferHookValidationFlow::DelayedSigning,
            true,
            true,
        )
        .await;

        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Mutable transfer-hook authority found on mint account"));
    }

    #[test]
    fn test_is_fee_payer_in_signers_legacy_fee_payer_is_signer() {
        let fee_payer = setup_or_get_test_signer();
        let other_signer = Keypair::new();
        let recipient = Keypair::new();

        let instruction = transfer(&other_signer.pubkey(), &recipient.pubkey(), 1000);

        let message = VersionedMessage::Legacy(Message::new(&[instruction], Some(&fee_payer)));

        let resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        assert!(FeeConfigUtil::is_fee_payer_in_signers(&resolved_transaction, &fee_payer).unwrap());
    }

    #[test]
    fn test_is_fee_payer_in_signers_legacy_fee_payer_not_signer() {
        let fee_payer_pubkey = setup_or_get_test_signer();
        let sender = Keypair::new();
        let recipient = Keypair::new();

        let instruction = transfer(&sender.pubkey(), &recipient.pubkey(), 1000);

        let message =
            VersionedMessage::Legacy(Message::new(&[instruction], Some(&sender.pubkey())));

        let resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        assert!(!FeeConfigUtil::is_fee_payer_in_signers(&resolved_transaction, &fee_payer_pubkey)
            .unwrap());
    }

    #[test]
    fn test_is_fee_payer_in_signers_v0_fee_payer_is_signer() {
        let fee_payer = setup_or_get_test_signer();
        let other_signer = Keypair::new();
        let recipient = Keypair::new();

        let v0_message = v0::Message::try_compile(
            &fee_payer,
            &[transfer(&other_signer.pubkey(), &recipient.pubkey(), 1000)],
            &[],
            Hash::default(),
        )
        .expect("Failed to compile V0 message");

        let message = VersionedMessage::V0(v0_message);
        let resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        assert!(FeeConfigUtil::is_fee_payer_in_signers(&resolved_transaction, &fee_payer).unwrap());
    }

    #[test]
    fn test_is_fee_payer_in_signers_v0_fee_payer_not_signer() {
        let fee_payer_pubkey = setup_or_get_test_signer();
        let sender = Keypair::new();
        let recipient = Keypair::new();

        let v0_message = v0::Message::try_compile(
            &sender.pubkey(),
            &[transfer(&sender.pubkey(), &recipient.pubkey(), 1000)],
            &[],
            Hash::default(),
        )
        .expect("Failed to compile V0 message");

        let message = VersionedMessage::V0(v0_message);
        let resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        assert!(!FeeConfigUtil::is_fee_payer_in_signers(&resolved_transaction, &fee_payer_pubkey)
            .unwrap());
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_transfer() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();

        let transfer_instruction = transfer(&fee_payer, &recipient, 100_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[transfer_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 100_000, "Transfer from fee payer should add to outflow");

        let sender = Pubkey::new_unique();
        let transfer_instruction = transfer(&sender, &fee_payer, 50_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[transfer_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, -50_000, "Transfer to fee payer should be negative (net inflow)");

        let other_sender = Pubkey::new_unique();
        let transfer_instruction = transfer(&other_sender, &recipient, 500_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[transfer_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0, "Transfer from other account should not affect outflow");
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_transfer_with_seed() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let transfer_instruction = transfer_with_seed(
            &fee_payer,
            &fee_payer,
            "test_seed".to_string(),
            &SYSTEM_PROGRAM_ID,
            &recipient,
            150_000,
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[transfer_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 150_000, "TransferWithSeed from fee payer should add to outflow");

        let other_sender = Pubkey::new_unique();
        let transfer_instruction = transfer_with_seed(
            &other_sender,
            &other_sender,
            "test_seed".to_string(),
            &SYSTEM_PROGRAM_ID,
            &fee_payer,
            75_000,
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[transfer_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, -75_000,
            "TransferWithSeed to fee payer should be negative (net inflow)"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_create_account() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let new_account = Pubkey::new_unique();
        let create_instruction =
            create_account(&fee_payer, &new_account, 200_000, 100, &SYSTEM_PROGRAM_ID);
        let message =
            VersionedMessage::Legacy(Message::new(&[create_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 200_000, "CreateAccount funded by fee payer should add to outflow");

        let other_funder = Pubkey::new_unique();
        let create_instruction =
            create_account(&other_funder, &new_account, 1_000_000, 100, &SYSTEM_PROGRAM_ID);
        let message =
            VersionedMessage::Legacy(Message::new(&[create_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0, "CreateAccount funded by other account should not affect outflow");
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_extend_program() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let rent = 1_000_000u64;

        let mocked_rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                solana_client::rpc_request::RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(rent),
            )
            .build();
        let config = get_config().unwrap();

        let ix = solana_loader_v3_interface::instruction::extend_program(
            &program,
            Some(&fee_payer),
            4096,
        );
        let message = VersionedMessage::Legacy(Message::new(&[ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, rent as i128,
            "fee-payer-funded ExtendProgram rent should count as outflow"
        );

        let other_payer = Pubkey::new_unique();
        let ix = solana_loader_v3_interface::instruction::extend_program(
            &program,
            Some(&other_payer),
            4096,
        );
        let message = VersionedMessage::Legacy(Message::new(&[ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0, "extension funded by another payer should not affect outflow");

        let ix = solana_loader_v3_interface::instruction::extend_program(&program, None, 4096);
        let message = VersionedMessage::Legacy(Message::new(&[ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0, "extension with no payer should not affect outflow");
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_create_account_with_seed() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let new_account = Pubkey::new_unique();
        let create_instruction = create_account_with_seed(
            &fee_payer,
            &new_account,
            &fee_payer,
            "test_seed",
            300_000,
            100,
            &SYSTEM_PROGRAM_ID,
        );
        let message =
            VersionedMessage::Legacy(Message::new(&[create_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 300_000,
            "CreateAccountWithSeed funded by fee payer should add to outflow"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_nonce_withdraw_with_fee_payer_as_extra_signer() {
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let mut withdraw_instruction = withdraw_nonce_account(
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            50_000,
        );
        withdraw_instruction.accounts.push(AccountMeta::new_readonly(fee_payer, true));
        let message =
            VersionedMessage::Legacy(Message::new(&[withdraw_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = setup_or_get_test_config();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 50_000);
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_nonce_authorize_hands_off_balance() {
        let nonce_balance = 5_000_000;
        let mocked_rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(Account {
                lamports: nonce_balance,
                data: vec![0; 80],
                owner: SYSTEM_PROGRAM_ID,
                executable: false,
                rent_epoch: 0,
            })])
            .build();
        let fee_payer = Pubkey::new_unique();
        let nonce_account = Pubkey::new_unique();
        let config = setup_or_get_test_config();

        let outflow_for = |new_authority: Pubkey| {
            let instruction = authorize_nonce_account(&nonce_account, &fee_payer, &new_authority);
            let message = VersionedMessage::Legacy(Message::new(&[instruction], Some(&fee_payer)));
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap()
        };

        let mut handoff = outflow_for(Pubkey::new_unique());
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut handoff,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, nonce_balance as i128);

        let mut keep = outflow_for(fee_payer);
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut keep,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0);
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_nonce_withdraw() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let nonce_account = Pubkey::new_unique();
        let fee_payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let withdraw_instruction =
            withdraw_nonce_account(&nonce_account, &fee_payer, &recipient, 50_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[withdraw_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = setup_or_get_test_config();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 50_000,
            "WithdrawNonceAccount with fee payer as authority to third party should count as outflow"
        );

        let nonce_account = Pubkey::new_unique();
        let withdraw_instruction =
            withdraw_nonce_account(&nonce_account, &fee_payer, &fee_payer, 25_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[withdraw_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = setup_or_get_test_config();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 0,
            "WithdrawNonceAccount from a fee-payer-controlled nonce account back to fee payer should be neutral"
        );

        let other_authority = Pubkey::new_unique();
        let withdraw_instruction =
            withdraw_nonce_account(&nonce_account, &other_authority, &fee_payer, 25_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[withdraw_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = setup_or_get_test_config();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 0,
            "WithdrawNonceAccount to the fee payer must not offset other outflow: as the recipient it signs, so the nonce account may be its own"
        );

        let other_authority = Pubkey::new_unique();
        let other_recipient = Pubkey::new_unique();
        let withdraw_instruction =
            withdraw_nonce_account(&nonce_account, &other_authority, &other_recipient, 75_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[withdraw_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = setup_or_get_test_config();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 0,
            "WithdrawNonceAccount where fee payer is neither authority nor recipient should be zero"
        );

        let withdraw_instruction =
            withdraw_nonce_account(&fee_payer, &other_authority, &other_recipient, 60_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[withdraw_instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = setup_or_get_test_config();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 60_000,
            "WithdrawNonceAccount from the fee payer itself to a third party should count as outflow"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_alt_close_lookup_table() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let lookup_table_account = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let alt_account = AccountMockBuilder::new()
            .with_owner(ADDRESS_LOOKUP_TABLE_PROGRAM_ID)
            .with_lamports(2_000_000)
            .build();
        let mocked_rpc_client = RpcMockBuilder::new().build_with_sequential_accounts(vec![
            &alt_account,
            &alt_account,
            &alt_account,
        ]);

        let mut resolved_transaction = create_alt_close_resolved_transaction(
            &fee_payer,
            &fee_payer,
            &lookup_table_account,
            &recipient,
        );
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 2_000_000,
            "ALT close to a third party should count the full table balance as fee payer outflow"
        );

        let mut resolved_transaction = create_alt_close_resolved_transaction(
            &fee_payer,
            &fee_payer,
            &lookup_table_account,
            &fee_payer,
        );
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 0,
            "ALT close back to the fee payer should be treated as internal movement"
        );

        let other_authority = Pubkey::new_unique();
        let mut resolved_transaction = create_alt_close_resolved_transaction(
            &fee_payer,
            &other_authority,
            &lookup_table_account,
            &fee_payer,
        );
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, -2_000_000,
            "ALT close into the fee payer from an unrelated authority should be treated as inflow"
        );
    }

    async fn outflow_of(fee_payer: &Pubkey, ix: Instruction, rpc_client: &RpcClient) -> i128 {
        let message = VersionedMessage::Legacy(Message::new(&[ix], Some(fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        FeeConfigUtil::calculate_fee_payer_outflow(
            fee_payer,
            &mut resolved,
            rpc_client,
            &get_config().unwrap(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_unwrap_lamports() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let source_account = AccountMockBuilder::new().with_lamports(5_000_000).build();
        let no_rpc = RpcMockBuilder::new().build();

        for program_id in [spl_token_interface::id(), spl_token_2022_interface::id()] {
            let ix = spl_token_interface::instruction::unwrap_lamports(
                &spl_token_interface::id(),
                &source,
                &recipient,
                &fee_payer,
                &[],
                Some(1_500_000),
            )
            .unwrap();
            let ix = Instruction { program_id, ..ix };
            assert_eq!(outflow_of(&fee_payer, ix.clone(), &no_rpc).await, 1_500_000);

            let rpc_client =
                RpcMockBuilder::new().build_with_sequential_accounts(vec![&source_account]);
            let mut full_unwrap = ix.clone();
            full_unwrap.data = spl_token_interface::instruction::TokenInstruction::UnwrapLamports {
                amount: None.into(),
            }
            .pack();
            assert_eq!(
                outflow_of(&fee_payer, full_unwrap, &rpc_client).await,
                5_000_000,
                "Unwrapping the whole balance must count the source balance"
            );

            let mut to_fee_payer = ix.clone();
            to_fee_payer.accounts[1].pubkey = fee_payer;
            assert_eq!(outflow_of(&fee_payer, to_fee_payer, &no_rpc).await, 0);
        }
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_full_unwrap_counts_same_transaction_deposits() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let payer = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let source_account = AccountMockBuilder::new().with_lamports(5_000_000).build();
        let native_mint = spl_token_interface::native_mint::id();

        let deposit = spl_token_interface::instruction::transfer_checked(
            &spl_token_interface::id(),
            &Pubkey::new_unique(),
            &native_mint,
            &source,
            &payer,
            &[],
            2_000_000,
            9,
        )
        .unwrap();
        let full_unwrap = spl_token_interface::instruction::unwrap_lamports(
            &spl_token_interface::id(),
            &source,
            &recipient,
            &fee_payer,
            &[],
            None,
        )
        .unwrap();

        let message =
            VersionedMessage::Legacy(Message::new(&[deposit, full_unwrap], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&source_account]);
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &rpc_client,
            &get_config().unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(outflow, 7_000_000);
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_burn() {
        let mint = Pubkey::new_unique();
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(false)
            .with_allowed_tokens(vec![mint.to_string()])
            .build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let source = Pubkey::new_unique();

        let burn = spl_token_interface::instruction::burn(
            &spl_token_interface::id(),
            &source,
            &mint,
            &fee_payer,
            &[],
            100_000_000,
        )
        .unwrap();
        let burn_checked = spl_token_2022_interface::instruction::burn_checked(
            &spl_token_2022_interface::id(),
            &source,
            &mint,
            &fee_payer,
            &[],
            100_000_000,
            6,
        )
        .unwrap();
        for ix in [burn, burn_checked] {
            let rpc_client = RpcMockBuilder::new().with_mint_account(6).build();
            assert_eq!(
                outflow_of(&fee_payer, ix.clone(), &rpc_client).await,
                100_000_000,
                "A fee-payer burn must count the priced token value as outflow"
            );

            let mut other_owner = ix;
            other_owner.accounts[2].pubkey = Pubkey::new_unique();
            assert_eq!(outflow_of(&fee_payer, other_owner, &rpc_client).await, 0);
        }
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_lamport_outflow_excludes_token_value() {
        let mint = Pubkey::new_unique();
        let _m = ConfigMockBuilder::new()
            .with_cache_enabled(false)
            .with_allowed_tokens(vec![mint.to_string()])
            .build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let burn = spl_token_interface::instruction::burn(
            &spl_token_interface::id(),
            &Pubkey::new_unique(),
            &mint,
            &fee_payer,
            &[],
            100_000_000,
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(
            &[transfer(&fee_payer, &Pubkey::new_unique(), 100_000), burn],
            Some(&fee_payer),
        ));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let rpc_client = RpcMockBuilder::new().with_mint_account(6).build();
        let config = get_config().unwrap();

        let total = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &rpc_client,
            &config,
        )
        .await
        .unwrap();
        let lamports = FeeConfigUtil::calculate_fee_payer_lamport_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(total, 100_100_000);
        assert_eq!(lamports, 100_000, "Token value never leaves the fee payer's SOL balance");
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_withdraw_excess_lamports() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let source_account = AccountMockBuilder::new().with_lamports(3_000_000).build();
        let rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                solana_client::rpc_request::RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(2_039_280),
            )
            .build_with_sequential_accounts(vec![&source_account]);

        let ix = spl_token_2022_interface::instruction::withdraw_excess_lamports(
            &spl_token_2022_interface::id(),
            &source,
            &recipient,
            &fee_payer,
            &[],
        )
        .unwrap();
        assert_eq!(outflow_of(&fee_payer, ix.clone(), &rpc_client).await, 960_720);

        let mut to_fee_payer = ix;
        to_fee_payer.accounts[1].pubkey = fee_payer;
        assert_eq!(outflow_of(&fee_payer, to_fee_payer, &rpc_client).await, 0);
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_accepts_accounts_created_in_the_transaction() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let account = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let not_found =
            RpcMockBuilder::new().build_with_sequential_account_responses(vec![None; 3]);

        let nonce_handoff = authorize_nonce_account(&account, &fee_payer, &recipient);
        let full_unwrap = spl_token_interface::instruction::unwrap_lamports(
            &spl_token_interface::id(),
            &account,
            &recipient,
            &fee_payer,
            &[],
            None,
        )
        .unwrap();
        let withdraw_excess = spl_token_2022_interface::instruction::withdraw_excess_lamports(
            &spl_token_2022_interface::id(),
            &account,
            &recipient,
            &fee_payer,
            &[],
        )
        .unwrap();

        for ix in [nonce_handoff, full_unwrap, withdraw_excess] {
            assert_eq!(
                outflow_of(&fee_payer, ix, &not_found).await,
                0,
                "an account that does not exist yet holds nothing before the transaction"
            );
        }
    }

    #[tokio::test]
    async fn outflow_batches_unique_keys_and_reuses_them_for_payment() {
        let fee_payer = Pubkey::new_unique();
        let user = Pubkey::new_unique();
        let source = Pubkey::new_unique();
        let destination = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let nonce = Pubkey::new_unique();
        let config = ConfigMockBuilder::new()
            .with_cache_enabled(false)
            .with_allowed_spl_paid_tokens(SplTokenConfig::Allowlist(vec![mint.to_string()]))
            .build();
        let payment = spl_token_interface::instruction::transfer_checked(
            &spl_token_interface::id(),
            &source,
            &mint,
            &destination,
            &user,
            &[],
            100,
            6,
        )
        .unwrap();
        let unwrap = spl_token_interface::instruction::unwrap_lamports(
            &spl_token_interface::id(),
            &destination,
            &user,
            &fee_payer,
            &[],
            None,
        )
        .unwrap();
        let handoff = authorize_nonce_account(&nonce, &fee_payer, &user);
        let message = VersionedMessage::Legacy(Message::new(
            &[handoff, payment, unwrap.clone(), unwrap],
            Some(&fee_payer),
        ));
        let mut tx = TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let (rpc, calls) = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![
                Some(AccountMockBuilder::new().with_lamports(20).build()),
                Some(
                    TokenAccountMockBuilder::new()
                        .with_owner(&fee_payer)
                        .with_mint(&mint)
                        .with_lamports(10)
                        .build(),
                ),
            ])
            .with_multiple_accounts_info(vec![Some(create_mock_token_account(&user, &mint))])
            .build_recording();

        let outflow =
            FeeConfigUtil::calculate_fee_payer_outflow(&fee_payer, &mut tx, &rpc, &config)
                .await
                .unwrap();
        assert_eq!(outflow, 20 + 2 * (10 + 100));
        assert_eq!(
            FeeConfigUtil::analyze_payment_instructions(&config, &mut tx, &rpc, &fee_payer, None)
                .await
                .unwrap(),
            (true, 0)
        );
        assert_eq!(calls.account_batches(), [vec![nonce, destination], vec![source]]);
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_reuses_first_snapshot_per_transaction() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let first_snapshot = AccountMockBuilder::new()
            .with_owner(ADDRESS_LOOKUP_TABLE_PROGRAM_ID)
            .with_lamports(2_000_000)
            .build();
        let second_snapshot = AccountMockBuilder::new()
            .with_owner(ADDRESS_LOOKUP_TABLE_PROGRAM_ID)
            .with_lamports(5_000_000)
            .build();
        let mocked_rpc_client = RpcMockBuilder::new()
            .build_with_sequential_accounts(vec![&first_snapshot, &second_snapshot]);
        let mut resolved_transaction = create_alt_close_resolved_transaction(
            &fee_payer,
            &fee_payer,
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
        );
        let config = get_config().unwrap();

        let validated = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        let priced = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(validated, 2_000_000);
        assert_eq!(
            priced, validated,
            "The outflow priced into the fee must be the one checked against max_allowed_lamports"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_counts_multisig_close_to_third_party() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let multisig = Pubkey::new_unique();
        let rent_account = AccountMockBuilder::new().with_lamports(2_157_600).build();
        let config = get_config().unwrap();
        let rpc_client = RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);

        let close_ix = spl_token_interface::instruction::close_account(
            &spl_token_interface::id(),
            &Pubkey::new_unique(),
            &Pubkey::new_unique(),
            &multisig,
            &[&fee_payer],
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(outflow, 2_157_600);
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_close_account() {
        let _m = ConfigMockBuilder::new().with_cache_enabled(false).build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let closed_account = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let other_authority = Pubkey::new_unique();
        let rent_account = AccountMockBuilder::new().with_lamports(2_157_600).build();
        let config = get_config().unwrap();

        let mocked_rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);
        let close_ix = spl_token_interface::instruction::close_account(
            &spl_token_interface::id(),
            &closed_account,
            &recipient,
            &fee_payer,
            &[],
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 2_157_600,
            "Fee-payer-authorized close to a third party should count the closed-account rent as outflow"
        );

        let mocked_rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);
        let close_ix = spl_token_interface::instruction::close_account(
            &spl_token_interface::id(),
            &closed_account,
            &fee_payer,
            &fee_payer,
            &[],
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0, "Close back to the fee payer should be neutral");

        let mocked_rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);
        let close_ix = spl_token_2022_interface::instruction::close_account(
            &spl_token_2022_interface::id(),
            &closed_account,
            &fee_payer,
            &other_authority,
            &[],
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 0,
            "Close into the fee payer must not credit the balance before the transaction, which earlier instructions can drain"
        );

        let mocked_rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);
        let close_ix = spl_token_interface::instruction::close_account(
            &spl_token_interface::id(),
            &closed_account,
            &fee_payer,
            &other_authority,
            &[],
        )
        .unwrap();
        let transfer_ix =
            solana_system_interface::instruction::transfer(&fee_payer, &recipient, 900_000_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[close_ix, transfer_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 900_000_000,
            "Close into the fee payer must not offset a real transfer out of the fee payer"
        );

        let mocked_rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);
        let close_ix = spl_token_interface::instruction::close_account(
            &spl_token_interface::id(),
            &closed_account,
            &recipient,
            &other_authority,
            &[],
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 0,
            "Close where the fee payer is neither authority nor recipient should be zero"
        );

        let mocked_rpc_client =
            RpcMockBuilder::new().build_with_sequential_accounts(vec![&rent_account]);
        let close_ix = spl_token_interface::instruction::close_account(
            &spl_token_interface::id(),
            &fee_payer,
            &recipient,
            &other_authority,
            &[],
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[close_ix], Some(&fee_payer)));
        let mut resolved =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 2_157_600,
            "Closing the fee payer account itself to a third party should count its balance"
        );
    }

    #[tokio::test]
    async fn test_estimate_kora_fee_margin_includes_alt_close_outflow() {
        let mut config = ConfigMockBuilder::new().with_cache_enabled(false).build();
        config.validation.price = PriceConfig { model: PriceModel::Margin { margin: 0.0 } };
        let _m =
            ConfigMockBuilder::new().with_validation(config.validation.clone()).build_and_setup();

        let fee_payer = Pubkey::new_unique();
        let lookup_table_account = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let alt_account = AccountMockBuilder::new()
            .with_owner(ADDRESS_LOOKUP_TABLE_PROGRAM_ID)
            .with_lamports(2_000_000)
            .build();
        let mocked_rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(alt_account)])
            .with_fee_estimate(10_000)
            .build();

        let mut resolved_transaction = create_alt_close_resolved_transaction(
            &fee_payer,
            &fee_payer,
            &lookup_table_account,
            &recipient,
        );
        let fee_calculation = FeeConfigUtil::estimate_kora_fee(
            &mut resolved_transaction,
            &fee_payer,
            false,
            &mocked_rpc_client,
            &config,
            TransferHookValidationFlow::DelayedSigning,
            None,
            false,
        )
        .await
        .unwrap();

        assert_eq!(fee_calculation.base_fee, 10_000);
        assert_eq!(fee_calculation.fee_payer_outflow, 2_000_000);
        assert_eq!(
            fee_calculation.total_fee_lamports, 2_010_000,
            "Margin pricing should include the full ALT close lamports in the quoted fee"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_multiple_instructions() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let sender = Pubkey::new_unique();
        let new_account = Pubkey::new_unique();

        let instructions = vec![
            transfer(&fee_payer, &recipient, 100_000),
            transfer(&sender, &fee_payer, 30_000),
            create_account(&fee_payer, &new_account, 50_000, 100, &SYSTEM_PROGRAM_ID),
        ];
        let message = VersionedMessage::Legacy(Message::new(&instructions, Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(
            outflow, 120_000,
            "Multiple instructions should sum correctly: 100000 - 30000 + 50000 = 120000"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_non_system_program() {
        setup_or_get_test_config();
        let mocked_rpc_client = RpcMockBuilder::new().build();
        let fee_payer = Pubkey::new_unique();
        let fake_program = Pubkey::new_unique();

        let instruction = Instruction::new_with_bincode(
            fake_program,
            &[0u8],
            vec![], // no accounts needed for this test
        );
        let message = VersionedMessage::Legacy(Message::new(&[instruction], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();
        assert_eq!(outflow, 0, "Non-system program should not affect outflow");
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_ata_idempotent_without_inner_create() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();

        let mocked_rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                solana_client::rpc_request::RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(2_039_280),
            )
            .build();

        let ata_ix =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &fee_payer,
                &owner,
                &mint,
                &spl_token_interface::id(),
            );
        let message = VersionedMessage::Legacy(Message::new(&[ata_ix], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(
            outflow, 2_039_280,
            "ATA idempotent without surfaced inner create should conservatively charge ATA rent"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_ata_not_double_counted_with_system_create() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let ata_address =
            spl_associated_token_account_interface::address::get_associated_token_address(
                &owner, &mint,
            );

        let mocked_rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                solana_client::rpc_request::RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(2_039_280),
            )
            .build();

        let ata_ix =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &fee_payer,
                &owner,
                &mint,
                &spl_token_interface::id(),
            );
        let system_create_ix =
            create_account(&fee_payer, &ata_address, 123_456, 165, &spl_token_interface::id());

        let message =
            VersionedMessage::Legacy(Message::new(&[ata_ix, system_create_ix], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(
            outflow, 123_456,
            "When SystemCreateAccount for the ATA is present, ATA rent fallback must not double count"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_duplicate_ata_idempotent_only_charged_once() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mint = Pubkey::new_unique();

        let mocked_rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                solana_client::rpc_request::RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(2_039_280),
            )
            .build();

        let ata_ix_1 =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &fee_payer,
                &owner,
                &mint,
                &spl_token_interface::id(),
            );
        let ata_ix_2 =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &fee_payer,
                &owner,
                &mint,
                &spl_token_interface::id(),
            );

        let message =
            VersionedMessage::Legacy(Message::new(&[ata_ix_1, ata_ix_2], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(
            outflow, 2_039_280,
            "Duplicate ATA creates for the same account should only charge rent once"
        );
    }

    #[tokio::test]
    async fn test_calculate_fee_payer_outflow_multiple_distinct_ata_idempotent_charged_per_ata() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let fee_payer = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let mint_a = Pubkey::new_unique();
        let mint_b = Pubkey::new_unique();

        let mocked_rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                solana_client::rpc_request::RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(2_039_280),
            )
            .build();

        let ata_ix_a =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &fee_payer,
                &owner,
                &mint_a,
                &spl_token_interface::id(),
            );
        let ata_ix_b =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &fee_payer,
                &owner,
                &mint_b,
                &spl_token_interface::id(),
            );

        let message =
            VersionedMessage::Legacy(Message::new(&[ata_ix_a, ata_ix_b], Some(&fee_payer)));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let outflow = FeeConfigUtil::calculate_fee_payer_outflow(
            &fee_payer,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &config,
        )
        .await
        .unwrap();

        assert_eq!(
            outflow, 4_078_560,
            "Distinct ATA creates should each contribute rent to outflow"
        );
    }

    #[tokio::test]
    async fn test_analyze_payment_instructions_with_payment() {
        let mint = Pubkey::new_unique();
        let _m = ConfigMockBuilder::new()
            .with_allowed_spl_paid_tokens(SplTokenConfig::Allowlist(vec![mint.to_string()]))
            .build_and_setup();
        let signer = setup_or_get_test_signer();

        let sender = Keypair::new();
        let mocked_account = create_mock_token_account(&signer, &mint);
        let sender_account = create_mock_token_account(&sender.pubkey(), &mint);
        let mocked_rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(sender_account), Some(mocked_account)])
            .build();

        let sender_token_account = get_associated_token_address(&sender.pubkey(), &mint);
        let payment_token_account = get_associated_token_address(&signer, &mint);

        let transfer_instruction = spl_token_interface::instruction::transfer(
            &spl_token_interface::id(),
            &sender_token_account,
            &payment_token_account,
            &sender.pubkey(),
            &[],
            1000,
        )
        .unwrap();

        let message = VersionedMessage::Legacy(Message::new(&[transfer_instruction], None));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let (has_payment, transfer_fees) = FeeConfigUtil::analyze_payment_instructions(
            &config,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &signer,
            None,
        )
        .await
        .unwrap();

        assert!(has_payment, "Should detect payment instruction");
        assert_eq!(transfer_fees, 0, "Should have no transfer fees for SPL token");
    }

    #[tokio::test]
    async fn test_analyze_payment_instructions_ignores_unsupported_token() {
        let _m = ConfigMockBuilder::new()
            .with_allowed_spl_paid_tokens(SplTokenConfig::Allowlist(vec![
                Pubkey::new_unique().to_string()
            ]))
            .build_and_setup();
        let signer = setup_or_get_test_signer();
        let junk_mint = Pubkey::new_unique();
        let sender = Keypair::new();
        let payment_account = create_mock_token_account(&signer, &junk_mint);
        let mocked_rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(payment_account.clone()), Some(payment_account)])
            .build();

        let transfer_instruction = spl_token_interface::instruction::transfer(
            &spl_token_interface::id(),
            &get_associated_token_address(&sender.pubkey(), &junk_mint),
            &get_associated_token_address(&signer, &junk_mint),
            &sender.pubkey(),
            &[],
            1000,
        )
        .unwrap();
        let message = VersionedMessage::Legacy(Message::new(&[transfer_instruction], None));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let (has_payment, _) = FeeConfigUtil::analyze_payment_instructions(
            &config,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &signer,
            None,
        )
        .await
        .unwrap();

        assert!(
            !has_payment,
            "A transfer of a token Kora does not accept must not waive the payment instruction fee"
        );
    }

    #[tokio::test]
    async fn test_analyze_payment_instructions_recognizes_in_transaction_payment_ata() {
        let mint = Pubkey::new_unique();
        let _m = ConfigMockBuilder::new()
            .with_allowed_spl_paid_tokens(SplTokenConfig::Allowlist(vec![mint.to_string()]))
            .build_and_setup();
        let signer = setup_or_get_test_signer();
        let sender = Keypair::new();
        let token2022_id = spl_token_2022_interface::id();

        let payment_ata =
            spl_associated_token_account_interface::address::get_associated_token_address_with_program_id(
                &signer,
                &mint,
                &token2022_id,
            );
        let sender_ata =
            spl_associated_token_account_interface::address::get_associated_token_address_with_program_id(
                &sender.pubkey(),
                &mint,
                &token2022_id,
            );

        let mint_account = crate::tests::account_mock::create_mock_token2022_mint_with_extensions(
            6,
            vec![ExtensionType::TransferFeeConfig],
        );

        // The payment ATA does not yet exist on-chain (created in this same transaction); the mint
        // exists. The estimator must still recognize the payment.
        let rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![None, None])
            .with_multiple_accounts_info(vec![Some(mint_account)])
            .with_epoch_info_mock()
            .build();

        let ata_create_ix =
            spl_associated_token_account_interface::instruction::create_associated_token_account_idempotent(
                &sender.pubkey(),
                &signer,
                &mint,
                &token2022_id,
            );
        #[allow(deprecated)]
        let transfer_ix = spl_token_2022_interface::instruction::transfer(
            &token2022_id,
            &sender_ata,
            &payment_ata,
            &sender.pubkey(),
            &[],
            1_000_000,
        )
        .unwrap();

        let message = VersionedMessage::Legacy(Message::new(&[ata_create_ix, transfer_ix], None));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let (has_payment, _transfer_fees) = FeeConfigUtil::analyze_payment_instructions(
            &config,
            &mut resolved_transaction,
            &rpc_client,
            &signer,
            None,
        )
        .await
        .unwrap();

        assert!(
            has_payment,
            "A payment ATA created in the same transaction must be recognized as a payment"
        );
    }

    #[tokio::test]
    async fn test_analyze_payment_instructions_without_payment() {
        let signer = setup_or_get_test_signer();
        setup_or_get_test_config();
        let mocked_rpc_client = create_mock_rpc_client_with_account(&Account::default());

        let sender = Keypair::new();
        let recipient = Pubkey::new_unique();

        let sol_transfer = transfer(&sender.pubkey(), &recipient, 100_000);

        let message = VersionedMessage::Legacy(Message::new(&[sol_transfer], None));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let (has_payment, transfer_fees) = FeeConfigUtil::analyze_payment_instructions(
            &config,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &signer,
            None,
        )
        .await
        .unwrap();

        assert!(!has_payment, "Should not detect payment instruction");
        assert_eq!(transfer_fees, 0, "Should have no transfer fees");
    }

    #[tokio::test]
    async fn test_analyze_payment_instructions_with_wrong_destination() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let signer = setup_or_get_test_signer();
        let sender = Keypair::new();
        let mint = Pubkey::new_unique();

        let mocked_account = create_mock_token_account(&sender.pubkey(), &mint);
        let mocked_rpc_client =
            RpcMockBuilder::new().with_multiple_accounts_info(vec![Some(mocked_account)]).build();

        let sender_token_account = get_associated_token_address(&sender.pubkey(), &mint);
        let recipient_token_account = get_associated_token_address(&sender.pubkey(), &mint);

        let transfer_instruction = spl_token_interface::instruction::transfer(
            &spl_token_interface::id(),
            &sender_token_account,
            &recipient_token_account,
            &sender.pubkey(),
            &[],
            1000,
        )
        .unwrap();

        let message = VersionedMessage::Legacy(Message::new(&[transfer_instruction], None));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let (has_payment, transfer_fees) = FeeConfigUtil::analyze_payment_instructions(
            &config,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &signer,
            None,
        )
        .await
        .unwrap();

        assert!(!has_payment, "Should not detect payment to wrong destination");
        assert_eq!(transfer_fees, 0, "Should have no transfer fees");
    }

    #[tokio::test]
    async fn test_estimate_transaction_fee_basic() {
        let _m = ConfigMockBuilder::new().build_and_setup();

        let fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();

        let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(5000).build();

        let transfer_instruction = transfer(&fee_payer.pubkey(), &recipient, 100_000);
        let message = VersionedMessage::Legacy(Message::new(
            &[transfer_instruction],
            Some(&fee_payer.pubkey()),
        ));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let result = FeeConfigUtil::estimate_transaction_fee(
            &mut resolved_transaction,
            &fee_payer.pubkey(),
            false,
            &mocked_rpc_client,
            &config,
            None,
            false,
        )
        .await
        .unwrap();

        // Should include base fee (5000) + fee payer outflow (100_000)
        assert_eq!(result.total_fee_lamports, 105_000, "Should return base fee + outflow");
    }

    #[tokio::test]
    async fn test_estimate_transaction_fee_includes_lighthouse_assertion_fee() {
        let _m = ConfigMockBuilder::new().build_and_setup();
        let fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let message = create_legacy_message(
            &fee_payer.pubkey(),
            &[
                ComputeBudgetInstruction::set_compute_unit_price(25_000),
                transfer(&fee_payer.pubkey(), &recipient, 100_000),
            ],
        );
        let config = get_config().unwrap();

        for (appends_assertion, expected) in [(false, 105_000), (true, 110_000)] {
            let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(5000).build();
            let mut resolved_transaction =
                TransactionUtil::new_unsigned_versioned_transaction_resolved(message.clone())
                    .unwrap();
            let result = FeeConfigUtil::estimate_transaction_fee(
                &mut resolved_transaction,
                &fee_payer.pubkey(),
                false,
                &mocked_rpc_client,
                &config,
                None,
                appends_assertion,
            )
            .await
            .unwrap();
            assert_eq!(result.total_fee_lamports, expected);
        }
    }

    #[tokio::test]
    async fn test_estimate_transaction_fee_kora_signer_not_in_signers() {
        let _m = ConfigMockBuilder::new().build_and_setup();

        let sender = Keypair::new();
        let kora_fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();

        let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(5000).build();

        let transfer_instruction = transfer(&sender.pubkey(), &recipient, 100_000);
        let message =
            VersionedMessage::Legacy(Message::new(&[transfer_instruction], Some(&sender.pubkey())));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let result = FeeConfigUtil::estimate_transaction_fee(
            &mut resolved_transaction,
            &kora_fee_payer.pubkey(),
            false,
            &mocked_rpc_client,
            &config,
            None,
            false,
        )
        .await
        .unwrap();

        // Should include base fee + kora signature fee since kora signer not in transaction signers
        assert_eq!(
            result.total_fee_lamports,
            5000 + LAMPORTS_PER_SIGNATURE,
            "Should add Kora signature fee"
        );
    }

    #[tokio::test]
    async fn test_estimate_transaction_fee_with_payment_required() {
        let _m = ConfigMockBuilder::new().build_and_setup();

        let fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();

        let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(5000).build();

        let transfer_instruction = transfer(&fee_payer.pubkey(), &recipient, 100_000);
        let message = VersionedMessage::Legacy(Message::new(
            &[transfer_instruction],
            Some(&fee_payer.pubkey()),
        ));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let result = FeeConfigUtil::estimate_transaction_fee(
            &mut resolved_transaction,
            &fee_payer.pubkey(),
            true, // payment required
            &mocked_rpc_client,
            &config,
            None,
            false,
        )
        .await
        .unwrap();

        let expected = 5000 + 100_000 + ESTIMATED_LAMPORTS_FOR_PAYMENT_INSTRUCTION;
        assert_eq!(
            result.total_fee_lamports, expected,
            "Should include payment instruction fee when required"
        );
    }

    #[tokio::test]
    async fn test_analyze_payment_instructions_with_multiple_payments() {
        let mint = Pubkey::new_unique();
        let _m = ConfigMockBuilder::new()
            .with_allowed_spl_paid_tokens(SplTokenConfig::Allowlist(vec![mint.to_string()]))
            .build_and_setup();
        let signer = setup_or_get_test_signer();

        let sender = Keypair::new();
        let mocked_account = create_mock_token_account(&signer, &mint);
        let sender_account = create_mock_token_account(&sender.pubkey(), &mint);
        let mocked_rpc_client = RpcMockBuilder::new()
            .with_multiple_accounts_info(vec![Some(sender_account), Some(mocked_account)])
            .build();
        let sender_token_account = get_associated_token_address(&sender.pubkey(), &mint);
        let payment_token_account = get_associated_token_address(&signer, &mint);

        let transfer_1 = spl_token_interface::instruction::transfer(
            &spl_token_interface::id(),
            &sender_token_account,
            &payment_token_account,
            &sender.pubkey(),
            &[],
            500,
        )
        .unwrap();

        let transfer_2 = spl_token_interface::instruction::transfer(
            &spl_token_interface::id(),
            &sender_token_account,
            &payment_token_account,
            &sender.pubkey(),
            &[],
            500,
        )
        .unwrap();

        let message = VersionedMessage::Legacy(Message::new(&[transfer_1, transfer_2], None));
        let mut resolved_transaction =
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();

        let config = get_config().unwrap();
        let (has_payment, transfer_fees) = FeeConfigUtil::analyze_payment_instructions(
            &config,
            &mut resolved_transaction,
            &mocked_rpc_client,
            &signer,
            None,
        )
        .await
        .unwrap();

        assert!(has_payment, "Should detect payment instructions");
        assert_eq!(transfer_fees, 0, "Should have no transfer fees for SPL tokens");
    }

    #[tokio::test]
    async fn test_transaction_fee_util_get_estimate_fee_legacy() {
        let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(7500).build();

        let fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let transfer_instruction = transfer(&fee_payer.pubkey(), &recipient, 50_000);

        let legacy_message = Message::new(&[transfer_instruction], Some(&fee_payer.pubkey()));
        let versioned_message = VersionedMessage::Legacy(legacy_message);

        let result = TransactionFeeUtil::get_estimate_fee(&mocked_rpc_client, &versioned_message)
            .await
            .unwrap();

        assert_eq!(result, 7500, "Should return mocked base fee for legacy message");
    }

    #[tokio::test]
    async fn test_transaction_fee_util_get_estimate_fee_v0() {
        let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(12500).build();

        let fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let transfer_instruction = transfer(&fee_payer.pubkey(), &recipient, 50_000);

        let v0_message = v0::Message::try_compile(
            &fee_payer.pubkey(),
            &[transfer_instruction],
            &[],
            Hash::default(),
        )
        .expect("Failed to compile V0 message");

        let versioned_message = VersionedMessage::V0(v0_message);

        let result = TransactionFeeUtil::get_estimate_fee(&mocked_rpc_client, &versioned_message)
            .await
            .unwrap();

        assert_eq!(result, 12500, "Should return mocked base fee for V0 message");
    }

    #[tokio::test]
    async fn test_transaction_fee_util_get_estimate_fee_v1() {
        let mocked_rpc_client = RpcMockBuilder::new().with_fee_estimate(9000).build();

        let fee_payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let transfer_instruction = transfer(&fee_payer.pubkey(), &recipient, 50_000);

        let v1_message = v1::Message::try_compile_with_config(
            &fee_payer.pubkey(),
            &[transfer_instruction],
            Hash::default(),
            v1::TransactionConfig::empty(),
        )
        .expect("Failed to compile V1 message");

        let versioned_message = VersionedMessage::V1(v1_message);

        let result = TransactionFeeUtil::get_estimate_fee(&mocked_rpc_client, &versioned_message)
            .await
            .unwrap();

        assert_eq!(result, 9000, "Should return mocked base fee for V1 message");
    }

    #[test]
    fn test_get_lighthouse_assertion_fee() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let resolve = |message| {
            TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap()
        };

        let price_only = resolve(create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_price(25_000),
                transfer(&payer, &recipient, 1_000),
            ],
        ));
        assert_eq!(
            TransactionFeeUtil::get_lighthouse_assertion_fee(&price_only, &payer, true).unwrap(),
            5_000,
            "The appended assertion raises the default limit by one instruction"
        );
        assert_eq!(
            TransactionFeeUtil::get_lighthouse_assertion_fee(&price_only, &payer, false).unwrap(),
            0
        );

        let mut capped_instructions =
            vec![ComputeBudgetInstruction::set_compute_unit_price(25_000)];
        capped_instructions.extend((0..7).map(|_| transfer(&payer, &recipient, 1_000)));
        let capped_estimate = resolve(create_legacy_message(&payer, &capped_instructions));
        assert_eq!(
            TransactionFeeUtil::get_lighthouse_assertion_fee(&capped_estimate, &payer, true).unwrap(),
            5_000,
            "Builtins get a lower runtime allocation, so a capped estimate still owes the assertion"
        );

        let explicit_limit = resolve(create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(300_000),
                ComputeBudgetInstruction::set_compute_unit_price(25_000),
                transfer(&payer, &recipient, 1_000),
            ],
        ));
        assert_eq!(
            TransactionFeeUtil::get_lighthouse_assertion_fee(&explicit_limit, &payer, true)
                .unwrap(),
            0
        );
    }

    #[test]
    fn test_get_lighthouse_assertion_fee_near_size_limit() {
        let payer = Pubkey::new_unique();
        let program = Pubkey::new_unique();
        let with_data = |len: usize| {
            TransactionUtil::new_unsigned_versioned_transaction_resolved(create_legacy_message(
                &payer,
                &[
                    ComputeBudgetInstruction::set_compute_unit_price(25_000),
                    Instruction::new_with_bytes(program, &vec![0; len], vec![]),
                ],
            ))
            .unwrap()
        };
        let size = |resolved: &VersionedTransactionResolved| {
            TransactionUtil::serialize_versioned_transaction(&resolved.transaction).unwrap().len()
        };
        let max_size = TransactionUtil::max_transaction_size(&with_data(0).transaction.message);

        let largest_fitting = (0..max_size)
            .rev()
            .find(|&len| {
                LighthouseUtil::assertion_fits(&with_data(len).transaction, &payer).unwrap()
            })
            .unwrap();
        let fits = with_data(largest_fitting);
        let overflows = with_data(largest_fitting + 1);
        assert!(
            size(&overflows) <= max_size,
            "The transaction must be valid without the assertion"
        );

        assert_eq!(
            TransactionFeeUtil::get_lighthouse_assertion_fee(&fits, &payer, true).unwrap(),
            5_000
        );
        assert_eq!(
            TransactionFeeUtil::get_lighthouse_assertion_fee(&overflows, &payer, true).unwrap(),
            0,
            "An assertion that does not fit is skipped at signing, so it must not be charged"
        );

        let skip_overflow =
            LighthouseConfig { enabled: true, fail_if_transaction_size_overflow: false };
        let mut signed = overflows.transaction.clone();
        assert!(!LighthouseUtil::add_fee_payer_assertion_for_balance(
            &mut signed,
            &payer,
            1_000_000,
            0,
            0,
            &skip_overflow,
        )
        .unwrap());
        assert_eq!(signed, overflows.transaction, "Signing must skip the unpriced assertion");
    }

    #[test]
    fn test_get_requested_priority_fee_legacy_price_and_limit() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let message = create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(300_000),
                ComputeBudgetInstruction::set_compute_unit_price(25_000),
                transfer(&payer, &recipient, 1_000),
            ],
        );

        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            7_500
        );
    }

    #[test]
    fn test_get_requested_priority_fee_reads_instructions_with_trailing_bytes() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let mut limit = ComputeBudgetInstruction::set_compute_unit_limit(300_000);
        limit.data.push(0);
        let mut price = ComputeBudgetInstruction::set_compute_unit_price(25_000);
        price.data.push(0);
        let message =
            create_legacy_message(&payer, &[limit, price, transfer(&payer, &recipient, 1_000)]);

        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            7_500
        );
    }

    #[test]
    fn test_get_requested_priority_fee_rounds_up() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let message = create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(100),
                ComputeBudgetInstruction::set_compute_unit_price(1),
                transfer(&payer, &recipient, 1_000),
            ],
        );

        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            1
        );
    }

    #[test]
    fn test_get_requested_priority_fee_price_without_limit_bills_per_instruction_default() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let message = create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_price(2_000),
                transfer(&payer, &recipient, 1_000),
            ],
        );

        // The transfer defaults to 200_000 CU and the price instruction is a builtin allocated
        // 3_000 CU, so 2_000 micro-lamports over 203_000 CU = 406 lamports. Billing the 1.4M
        // protocol maximum instead would overstate this sevenfold.
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            406
        );
    }

    #[test]
    fn test_get_requested_priority_fee_counts_every_compute_budget_builtin_allocation() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let message = create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_price(1_000_000),
                ComputeBudgetInstruction::request_heap_frame(64 * 1024),
                ComputeBudgetInstruction::set_loaded_accounts_data_size_limit(64 * 1024),
                transfer(&payer, &recipient, 1_000),
            ],
        );

        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            209_000
        );
    }

    #[test]
    fn test_get_requested_priority_fee_default_limit_clamps_to_protocol_maximum() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let mut instructions = vec![ComputeBudgetInstruction::set_compute_unit_price(2_000)];
        instructions.extend((0..8).map(|_| transfer(&payer, &recipient, 1_000)));
        let message = create_legacy_message(&payer, &instructions);

        // 8 instructions x 200_000 = 1.6M CU, over the 1.4M the runtime will grant,
        // so the fee is 2_000 micro-lamports over 1.4M = 2_800 lamports.
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            2_800
        );
    }

    #[test]
    fn test_get_requested_priority_fee_zero_without_price() {
        let payer = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();

        let no_compute_budget =
            create_legacy_message(&payer, &[transfer(&payer, &recipient, 1_000)]);
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(
                &no_compute_budget,
                no_compute_budget.static_account_keys()
            ),
            0
        );

        let zero_price = create_legacy_message(
            &payer,
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(300_000),
                ComputeBudgetInstruction::set_compute_unit_price(0),
                transfer(&payer, &recipient, 1_000),
            ],
        );
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(
                &zero_price,
                zero_price.static_account_keys()
            ),
            0
        );
    }

    #[test]
    fn test_get_requested_priority_fee_v1_reads_config() {
        let message = create_v1_message(
            &Pubkey::new_unique(),
            v1::TransactionConfig::empty().with_priority_fee(1_234).with_compute_unit_limit(200),
        );
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            1_234
        );

        let no_fee = create_v1_message(&Pubkey::new_unique(), v1::TransactionConfig::empty());
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&no_fee, no_fee.static_account_keys()),
            0
        );
    }

    #[test]
    fn test_get_requested_priority_fee_v1_ignores_compute_budget_instructions() {
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let message = v1::Message::try_compile_with_config(
            &payer.pubkey(),
            &[
                ComputeBudgetInstruction::set_compute_unit_price(50_000),
                transfer(&payer.pubkey(), &recipient, 1_000),
            ],
            Hash::default(),
            v1::TransactionConfig::empty(),
        )
        .expect("Failed to compile V1 message");

        // The runtime treats ComputeBudget instructions in V1 transactions as
        // no-ops; only the config field carries the priority fee.
        let message = VersionedMessage::V1(message);
        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, message.static_account_keys()),
            0
        );
    }

    #[test]
    fn test_get_requested_priority_fee_v0_with_alt_loaded_compute_budget() {
        let payer = Pubkey::new_unique();
        let limit_data = ComputeBudgetInstruction::set_compute_unit_limit(300_000).data;
        let price_data = ComputeBudgetInstruction::set_compute_unit_price(2_000).data;

        // The ComputeBudget program id lives past the static keys (loaded from a
        // lookup table); the runtime still processes these instructions, so the
        // extraction must resolve program ids against the full resolved key list.
        let message =
            create_v0_message_with_alt_loaded_program(&payer, vec![limit_data, price_data]);
        let resolved_keys = vec![payer, solana_compute_budget_interface::id()];

        assert_eq!(
            TransactionFeeUtil::get_requested_priority_fee(&message, &resolved_keys),
            600,
            "300_000 CU * 2_000 micro-lamports = 600 lamports must be counted \
             even when the ComputeBudget program is loaded via a lookup table"
        );
    }
}
