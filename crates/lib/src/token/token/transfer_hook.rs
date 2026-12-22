use crate::{
    cache::RequestAccounts,
    config::{Config, TransferHookPolicy},
    error::KoraError,
    token::{
        spl_token_2022::{Token2022Extensions, Token2022Mint, Token2022Program},
        spl_token_2022_util::{MintExtension, ParsedExtension},
        TokenInterface,
    },
    transaction::{
        IxUtils, ParsedSPLInstructionData, ParsedSPLInstructionType, TokenMovement,
        VersionedTransactionResolved,
    },
    validator::parse_pubkey_set,
};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::pubkey::Pubkey;
use std::collections::HashSet;

use super::{TokenUtil, TransferHookValidationFlow};

impl TokenUtil {
    pub(crate) fn should_reject_mutable_transfer_hook(
        config: &Config,
        validation_flow: TransferHookValidationFlow,
    ) -> bool {
        match config.validation.token_2022.transfer_hook_policy {
            TransferHookPolicy::DenyAll => true,
            TransferHookPolicy::DenyMutableForDelayedSigning => {
                matches!(validation_flow, TransferHookValidationFlow::DelayedSigning)
            }
            TransferHookPolicy::AllowAll => false,
        }
    }

    fn validate_immutable_transfer_hook_for_mint(
        mint: &Token2022Mint,
        mint_pubkey: &Pubkey,
    ) -> Result<(), KoraError> {
        if let Some(ParsedExtension::Mint(MintExtension::TransferHook(transfer_hook))) =
            mint.get_extension(spl_token_2022_interface::extension::ExtensionType::TransferHook)
        {
            if transfer_hook.authority != solana_nullable::MaybeNull::default() {
                return Err(KoraError::ValidationError(format!(
                    "Mutable transfer-hook authority found on mint account {mint_pubkey}",
                )));
            }
        }

        Ok(())
    }

    /// Unchecked movements need a source lookup first. Only fetch mints
    /// subject to this check, including when pricing is disabled.
    async fn validate_token2022_mints(
        config: &Config,
        rpc_client: &RpcClient,
        request: &RequestAccounts,
        movements: Vec<TokenMovement<'_>>,
        exempt: &HashSet<Pubkey>,
        validate: impl Fn(&Token2022Mint, &Pubkey) -> Result<(), KoraError>,
    ) -> Result<(), KoraError> {
        let sources: Vec<_> =
            movements.iter().filter(|m| m.mint.is_none()).map(|m| m.source_address).collect();
        let accounts = request.fetch(config, rpc_client, &sources).await?;
        let token_program = Token2022Program::new();
        let mut seen = HashSet::new();
        let mut mints = Vec::new();
        for movement in movements {
            let mint = match movement.mint {
                Some(mint) => mint,
                None => {
                    let source = accounts.require(&movement.source_address)?;
                    token_program.unpack_token_account(&source.data)?.mint()
                }
            };
            if !exempt.contains(&mint) && seen.insert(mint) {
                mints.push(mint);
            }
        }

        let accounts = request.fetch(config, rpc_client, &mints).await?;
        for mint in mints {
            let mint_state = token_program.unpack_mint(&mint, &accounts.require(&mint)?.data)?;
            let mint_with_extensions =
                mint_state.as_any().downcast_ref::<Token2022Mint>().ok_or_else(|| {
                    KoraError::SerializationError("Failed to downcast mint state.".to_string())
                })?;
            validate(mint_with_extensions, &mint)?;
        }
        Ok(())
    }

    /// Reject Token2022 transfers, burns and approvals authorized by the fee payer whose mint
    /// carries a blocked mint extension.
    pub async fn validate_fee_payer_token2022_transfer_mints(
        config: &Config,
        transaction_resolved: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        fee_payer: &Pubkey,
    ) -> Result<(), KoraError> {
        let token2022_config = &config.validation.token_2022;
        if token2022_config.blocked_mint_extensions.is_empty() {
            return Ok(());
        }

        let movements = ParsedSPLInstructionData::token_movement_instructions(
            transaction_resolved.get_or_parse_spl_instructions()?,
        )
        .filter_map(ParsedSPLInstructionData::token_movement)
        .filter(|m| m.is_2022 && IxUtils::fee_payer_signs(fee_payer, &m.owner, m.multisig_signers))
        .collect();
        Self::validate_token2022_mints(
            config,
            rpc_client,
            &transaction_resolved.request_accounts,
            movements,
            &HashSet::new(),
            |mint, address| {
                if mint
                    .get_extension_types()
                    .iter()
                    .any(|ext| token2022_config.is_mint_extension_blocked(*ext))
                {
                    return Err(KoraError::ValidationError(format!(
                        "Blocked mint extension found on mint account {address}",
                    )));
                }
                Ok(())
            },
        )
        .await
    }

    /// Validate that every Token2022 transfer in the transaction uses a mint with immutable
    /// transfer-hook authority (or no transfer-hook extension). Mints in `allowed_tokens` are
    /// exempt when `transfer_hook_policy` permits mutable authorities on this flow; every other
    /// mint must have an immutable authority under any policy.
    pub async fn validate_token2022_transfer_hooks_in_transaction(
        config: &Config,
        transaction_resolved: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        validation_flow: TransferHookValidationFlow,
    ) -> Result<(), KoraError> {
        let exempt_mints = if Self::should_reject_mutable_transfer_hook(config, validation_flow) {
            HashSet::new()
        } else {
            parse_pubkey_set(&config.validation.allowed_tokens)?
        };

        let movements = transaction_resolved
            .get_or_parse_spl_instructions()?
            .get(&ParsedSPLInstructionType::SplTokenTransfer)
            .into_iter()
            .flatten()
            .filter_map(ParsedSPLInstructionData::token_movement)
            .filter(|m| m.is_2022)
            .collect();
        Self::validate_token2022_mints(
            config,
            rpc_client,
            &transaction_resolved.request_accounts,
            movements,
            &exempt_mints,
            Self::validate_immutable_transfer_hook_for_mint,
        )
        .await
    }
}
