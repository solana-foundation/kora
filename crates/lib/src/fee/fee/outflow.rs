use std::collections::{HashMap, HashSet};

use crate::{
    cache::AccountBatch,
    config::Config,
    error::KoraError,
    sanitize_error,
    token::{
        spl_token_2022::Token2022Mint,
        token::{AtaCreationInstructionInfo, TokenType, TokenUtil},
    },
    transaction::{
        IxUtils, ParsedALTInstructionData, ParsedALTInstructionType,
        ParsedBpfLoaderUpgradeableInstructionData, ParsedBpfLoaderUpgradeableInstructionType,
        ParsedSPLInstructionData, ParsedSPLInstructionType, ParsedSystemInstructionData,
        ParsedSystemInstructionType, VersionedTransactionResolved,
    },
};

use solana_client::nonblocking::rpc_client::RpcClient;
use solana_program_pack::Pack;
use solana_sdk::pubkey::Pubkey;
use spl_token_2022_interface::{extension::ExtensionType, state::Account as Token2022Account};

use super::FeeConfigUtil;

/// Keep each operation even when several read the same pre-transaction balance.
enum AccountFlow {
    NonceHandoff,
    Close { inflow: bool, label: &'static str },
    SetAuthority { clearing: bool, is_2022: bool },
    FullUnwrap { deposits: u64 },
    WithdrawExcess,
}

impl FeeConfigUtil {
    fn estimate_ata_account_len(
        ata_creation: &AtaCreationInstructionInfo,
        mints: &AccountBatch,
        token2022_account_len_cache: &mut HashMap<Pubkey, usize>,
    ) -> Result<usize, KoraError> {
        if ata_creation.token_program == spl_token_interface::id() {
            return Ok(spl_token_interface::state::Account::LEN);
        }

        if ata_creation.token_program == spl_token_2022_interface::id() {
            if let Some(account_len) = token2022_account_len_cache.get(&ata_creation.mint) {
                return Ok(*account_len);
            }

            let mint_state = TokenUtil::unpack_mint_account(
                &ata_creation.mint,
                mints.require(&ata_creation.mint)?,
            )?;
            let account_len =
                if let Some(token2022_mint) = mint_state.as_any().downcast_ref::<Token2022Mint>() {
                    #[allow(deprecated)]
                    let mut required_account_extensions =
                        ExtensionType::get_required_init_account_extensions(
                            &token2022_mint.extensions_types,
                        );
                    if !required_account_extensions.contains(&ExtensionType::ImmutableOwner) {
                        required_account_extensions.push(ExtensionType::ImmutableOwner);
                    }

                    ExtensionType::try_calculate_account_len::<Token2022Account>(
                        &required_account_extensions,
                    )
                    .map_err(|e| {
                        KoraError::ValidationError(format!(
                            "Failed to estimate Token2022 ATA account size for mint {}: {}",
                            ata_creation.mint, e
                        ))
                    })?
                } else {
                    spl_token_interface::state::Account::LEN
                };

            token2022_account_len_cache.insert(ata_creation.mint, account_len);
            return Ok(account_len);
        }

        Err(KoraError::ValidationError(format!(
            "Unsupported token program {} for ATA {}; cannot safely estimate rent",
            ata_creation.token_program, ata_creation.ata_address
        )))
    }

    async fn calculate_ata_creation_outflow(
        fee_payer_pubkey: &Pubkey,
        transaction: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<u64, KoraError> {
        let ata_creations = TokenUtil::find_fee_payer_ata_creations(
            transaction.all_instructions(),
            fee_payer_pubkey,
        );
        if ata_creations.is_empty() {
            return Ok(0);
        }

        let system_created_accounts: HashSet<Pubkey> =
            transaction
                .get_or_parse_system_instructions()?
                .get(&ParsedSystemInstructionType::SystemCreateAccount)
                .unwrap_or(&vec![])
                .iter()
                .filter_map(|instruction| match instruction {
                    ParsedSystemInstructionData::SystemCreateAccount {
                        payer, new_account, ..
                    } if *payer == *fee_payer_pubkey => Some(*new_account),
                    _ => None,
                })
                .collect();
        let mut rent_cache_by_account_len: HashMap<usize, u64> = HashMap::new();
        let mut token2022_account_len_cache: HashMap<Pubkey, usize> = HashMap::new();
        let mut seen_ata_addresses = HashSet::new();
        let mut total = 0u64;

        // A simulated SystemCreateAccount CPI already accounts for this rent.
        let creations: Vec<_> = ata_creations
            .into_iter()
            .filter(|ata| {
                !system_created_accounts.contains(&ata.ata_address)
                    && seen_ata_addresses.insert(ata.ata_address)
            })
            .collect();
        let mint_keys: Vec<_> = creations
            .iter()
            .filter(|ata| ata.token_program == spl_token_2022_interface::id())
            .map(|ata| ata.mint)
            .collect();
        let mints =
            transaction.request_accounts.fetch_allow_cached(config, rpc_client, &mint_keys).await?;
        for ata_creation in creations {
            let account_len = Self::estimate_ata_account_len(
                &ata_creation,
                &mints,
                &mut token2022_account_len_cache,
            )?;

            let rent_lamports = if let Some(rent) = rent_cache_by_account_len.get(&account_len) {
                *rent
            } else {
                let rent = rpc_client
                    .get_minimum_balance_for_rent_exemption(account_len)
                    .await
                    .map_err(|e| {
                        KoraError::RpcError(format!(
                            "Failed to fetch rent exemption for account length {}: {}",
                            account_len,
                            sanitize_error!(e)
                        ))
                    })?;
                rent_cache_by_account_len.insert(account_len, rent);
                rent
            };

            total = total.checked_add(rent_lamports).ok_or_else(|| {
                log::error!(
                    "Outflow calculation overflow in ATA creation accounting: total={}, rent={}",
                    total,
                    rent_lamports
                );
                KoraError::ValidationError("Outflow calculation overflow".to_string())
            })?;
        }

        Ok(total)
    }

    fn add_outflow(total: &mut i128, lamports: u64, source: &str) -> Result<(), KoraError> {
        *total = total.checked_add(lamports as i128).ok_or_else(|| {
            log::error!("Outflow calculation overflow in {source}");
            KoraError::ValidationError("Outflow calculation overflow".to_string())
        })?;
        Ok(())
    }

    fn add_inflow(total: &mut i128, lamports: u64, source: &str) -> Result<(), KoraError> {
        *total = total.checked_sub(lamports as i128).ok_or_else(|| {
            log::error!("Inflow calculation overflow in {source}");
            KoraError::ValidationError("Inflow calculation overflow".to_string())
        })?;
        Ok(())
    }

    fn record_close(
        flows: &mut Vec<(Pubkey, AccountFlow)>,
        fee_payer: &Pubkey,
        closed_account: &Pubkey,
        fee_payer_is_authority: bool,
        recipient: &Pubkey,
        label: &'static str,
    ) {
        let is_fee_payer_source = fee_payer_is_authority || closed_account == fee_payer;
        let inflow = recipient == fee_payer;
        if is_fee_payer_source != inflow {
            flows.push((*closed_account, AccountFlow::Close { inflow, label }));
        }
    }

    // A transfer into an account handed to another authority also leaves
    // Kora. Include it even when the account is created in this transaction.
    fn charge_handoff_deposits(
        account: &Pubkey,
        fee_payer: &Pubkey,
        transfers: &[ParsedSPLInstructionData],
        outflows: &mut Vec<ParsedSPLInstructionData>,
    ) {
        for transfer in transfers {
            let ParsedSPLInstructionData::SplTokenTransfer {
                amount,
                owner,
                multisig_signers,
                mint,
                source_address,
                destination_address,
                is_2022,
            } = transfer
            else {
                continue;
            };
            if destination_address == account
                && !IxUtils::fee_payer_signs(fee_payer, owner, multisig_signers)
            {
                outflows.push(ParsedSPLInstructionData::SplTokenApprove {
                    amount: *amount,
                    owner: *fee_payer,
                    multisig_signers: vec![],
                    mint: *mint,
                    source_address: *source_address,
                    is_2022: *is_2022,
                });
            }
        }
    }

    fn charged_amount_from(
        outflows: &[ParsedSPLInstructionData],
        fee_payer: &Pubkey,
        account: &Pubkey,
    ) -> u64 {
        outflows
            .iter()
            .filter_map(ParsedSPLInstructionData::token_movement)
            .filter(|movement| {
                movement.source_address == *account
                    && IxUtils::fee_payer_signs(
                        fee_payer,
                        &movement.owner,
                        movement.multisig_signers,
                    )
            })
            .fold(0u64, |total, movement| total.saturating_add(movement.amount))
    }

    /// Calculate the total outflow (SOL + SPL token value) that could occur for a fee payer account in a transaction.
    /// This includes SOL transfers, account creation, SPL token transfers, and other operations that could drain the fee payer's balance.
    pub async fn calculate_fee_payer_outflow(
        fee_payer_pubkey: &Pubkey,
        transaction: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<i128, KoraError> {
        let (lamport_total, spl_value) =
            Self::fee_payer_flows(fee_payer_pubkey, transaction, rpc_client, config).await?;
        lamport_total.checked_add(spl_value as i128).ok_or_else(|| {
            log::error!("Fee payer outflow overflow: sol={}, spl={}", lamport_total, spl_value);
            KoraError::ValidationError("Fee payer outflow calculation overflow".to_string())
        })
    }

    /// Net SOL the transaction may move out of fee-payer-controlled accounts, without the
    /// lamport value of SPL token movements, which never leave the fee payer's SOL balance.
    pub async fn calculate_fee_payer_lamport_outflow(
        fee_payer_pubkey: &Pubkey,
        transaction: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<u64, KoraError> {
        let (lamport_total, _) =
            Self::fee_payer_flows(fee_payer_pubkey, transaction, rpc_client, config).await?;
        u64::try_from(lamport_total.max(0)).map_err(|_| {
            KoraError::ValidationError("Fee payer lamport outflow exceeds u64 range".to_string())
        })
    }

    async fn fee_payer_flows(
        fee_payer_pubkey: &Pubkey,
        transaction: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<(i128, u64), KoraError> {
        if let Some(flows) = transaction.cached_fee_payer_outflow(fee_payer_pubkey) {
            return Ok(flows);
        }
        let flows =
            Self::compute_fee_payer_flows(fee_payer_pubkey, transaction, rpc_client, config)
                .await?;
        transaction.cache_fee_payer_outflow(*fee_payer_pubkey, flows);
        Ok(flows)
    }

    async fn compute_fee_payer_flows(
        fee_payer_pubkey: &Pubkey,
        transaction: &mut VersionedTransactionResolved,
        rpc_client: &RpcClient,
        config: &Config,
    ) -> Result<(i128, u64), KoraError> {
        // Use i128 to correctly handle net outflow when inflows are processed
        // before outflows. With u64, saturating_sub on 0 would silently discard inflows.
        let mut total: i128 = 0;
        let mut flows = Vec::new();

        let parsed_system_instructions = transaction.get_or_parse_system_instructions()?;

        for instruction in parsed_system_instructions
            .get(&ParsedSystemInstructionType::SystemTransfer)
            .unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemTransfer { lamports, sender, receiver } =
                instruction
            {
                if *sender == *fee_payer_pubkey {
                    Self::add_outflow(&mut total, *lamports, "SystemTransfer")?;
                }
                if *receiver == *fee_payer_pubkey {
                    Self::add_inflow(&mut total, *lamports, "SystemTransfer")?;
                }
            }
        }

        for instruction in parsed_system_instructions
            .get(&ParsedSystemInstructionType::SystemCreateAccount)
            .unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemCreateAccount { lamports, payer, .. } =
                instruction
            {
                if *payer == *fee_payer_pubkey {
                    Self::add_outflow(&mut total, *lamports, "SystemCreateAccount")?;
                }
            }
        }

        for instruction in parsed_system_instructions
            .get(&ParsedSystemInstructionType::SystemWithdrawNonceAccount)
            .unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemWithdrawNonceAccount {
                lamports,
                nonce_account,
                nonce_authority,
                recipient,
                extra_signers,
            } = instruction
            {
                // An Allocate leaves the fee payer holding zeroed data, which the System Program
                // reads as an uninitialized nonce account that only the nonce account itself needs
                // to sign for withdrawing, so the fee payer controls it regardless of the authority.
                let fee_payer_controlled =
                    IxUtils::fee_payer_signs(fee_payer_pubkey, nonce_authority, extra_signers)
                        || *nonce_account == *fee_payer_pubkey;
                if *recipient == *fee_payer_pubkey {
                    // As the recipient the fee payer also signs, which authorizes a withdrawal
                    // from any nonce account whose stored authority it is. Those lamports may
                    // already be its own, so they never offset other outflow.
                    continue;
                } else if fee_payer_controlled {
                    // The lamports leave a nonce account the fee payer controls for a third
                    // party, so count them as outflow so that max_allowed_lamports enforcement
                    // is not bypassed.
                    Self::add_outflow(&mut total, *lamports, "SystemWithdrawNonceAccount")?;
                }
            }
        }

        for instruction in parsed_system_instructions
            .get(&ParsedSystemInstructionType::SystemAuthorizeNonceAccount)
            .unwrap_or(&vec![])
        {
            if let ParsedSystemInstructionData::SystemAuthorizeNonceAccount {
                nonce_account,
                nonce_authority,
                new_authority,
                extra_signers,
            } = instruction
            {
                if IxUtils::fee_payer_signs(fee_payer_pubkey, nonce_authority, extra_signers)
                    && *new_authority != *fee_payer_pubkey
                {
                    flows.push((*nonce_account, AccountFlow::NonceHandoff));
                }
            }
        }

        let parsed_alt_instructions = transaction.get_or_parse_alt_instructions()?;
        for instruction in parsed_alt_instructions
            .get(&ParsedALTInstructionType::AltCloseLookupTable)
            .unwrap_or(&vec![])
        {
            if let ParsedALTInstructionData::AltCloseLookupTable {
                lookup_table_account,
                lookup_table_authority,
                recipient,
            } = instruction
            {
                Self::record_close(
                    &mut flows,
                    fee_payer_pubkey,
                    lookup_table_account,
                    lookup_table_authority == fee_payer_pubkey,
                    recipient,
                    "AltCloseLookupTable",
                );
            }
        }

        // Loader-v3 ExtendProgram/ExtendProgramChecked grow a ProgramData account and top up its
        // rent from the payer. When the fee payer funds the extension, count that rent so a large
        // extension cannot bypass max_allowed_lamports.
        let bpf_v3_instructions = transaction.get_or_parse_bpf_loader_upgradeable_instructions()?;
        for instruction in [
            ParsedBpfLoaderUpgradeableInstructionType::ExtendProgram,
            ParsedBpfLoaderUpgradeableInstructionType::ExtendProgramChecked,
        ]
        .iter()
        .flat_map(|ty| bpf_v3_instructions.get(ty).map(Vec::as_slice).unwrap_or(&[]))
        {
            let (payer, additional_bytes) = match instruction {
                ParsedBpfLoaderUpgradeableInstructionData::ExtendProgram {
                    payer,
                    additional_bytes,
                    ..
                }
                | ParsedBpfLoaderUpgradeableInstructionData::ExtendProgramChecked {
                    payer,
                    additional_bytes,
                    ..
                } => (payer, *additional_bytes),
                _ => continue,
            };

            if *payer == Some(*fee_payer_pubkey) {
                // Conservatively charge the rent-exempt minimum for the added bytes per extension
                // (matching the ATA-creation accounting below).
                let extension_rent = rpc_client
                    .get_minimum_balance_for_rent_exemption(additional_bytes as usize)
                    .await?;
                Self::add_outflow(&mut total, extension_rent, "ExtendProgram rent")?;
            }
        }

        // ATA Create/CreateIdempotent can be no-ops during simulation depending on prestate.
        // Charge conservative rent for fee-payer-funded ATA creations whenever inner SystemCreateAccount
        // did not surface, preventing stale-state rent drain windows.
        let ata_outflow =
            Self::calculate_ata_creation_outflow(fee_payer_pubkey, transaction, rpc_client, config)
                .await?;
        total = total.checked_add(ata_outflow as i128).ok_or_else(|| {
            log::error!(
                "Outflow calculation overflow in ATA accounting: sol_total={}, ata_outflow={}",
                total,
                ata_outflow
            );
            KoraError::ValidationError("Outflow calculation overflow".to_string())
        })?;

        let spl_instructions = transaction.get_or_parse_spl_instructions()?;
        let empty_vec = vec![];
        let mut spl_token_outflows: Vec<ParsedSPLInstructionData> =
            ParsedSPLInstructionData::token_movement_instructions(spl_instructions)
                .cloned()
                .collect();

        for instruction in spl_instructions
            .get(&ParsedSPLInstructionType::SplTokenSetAuthority)
            .unwrap_or(&empty_vec)
        {
            if let ParsedSPLInstructionData::SplTokenSetAuthority {
                account,
                authority,
                multisig_signers,
                new_authority,
                is_token_account_control: true,
                is_2022,
                ..
            } = instruction
            {
                if !IxUtils::fee_payer_signs(fee_payer_pubkey, authority, multisig_signers)
                    || *new_authority == Some(*fee_payer_pubkey)
                {
                    continue;
                }
                flows.push((
                    *account,
                    AccountFlow::SetAuthority {
                        clearing: new_authority.is_none(),
                        is_2022: *is_2022,
                    },
                ));
            }
        }

        // A fee-payer-authorized close to a third party moves the closed account's rent out.
        let close_accounts = spl_instructions
            .get(&ParsedSPLInstructionType::SplTokenCloseAccount)
            .unwrap_or(&empty_vec);
        for instruction in close_accounts {
            if let ParsedSPLInstructionData::SplTokenCloseAccount {
                owner,
                multisig_signers,
                account,
                destination,
                ..
            } = instruction
            {
                if destination == fee_payer_pubkey {
                    continue;
                }
                Self::record_close(
                    &mut flows,
                    fee_payer_pubkey,
                    account,
                    IxUtils::fee_payer_signs(fee_payer_pubkey, owner, multisig_signers),
                    destination,
                    "SplTokenCloseAccount",
                );
            }
        }

        let unwraps = spl_instructions
            .get(&ParsedSPLInstructionType::SplTokenUnwrapLamports)
            .unwrap_or(&empty_vec);
        for instruction in unwraps {
            if let ParsedSPLInstructionData::SplTokenUnwrapLamports {
                source,
                destination,
                amount,
                owner,
                multisig_signers,
                ..
            } = instruction
            {
                if !Self::fee_payer_moves_lamports_out(
                    fee_payer_pubkey,
                    owner,
                    multisig_signers,
                    destination,
                ) {
                    continue;
                }
                let lamports = match amount {
                    Some(amount) => *amount,
                    None => {
                        let deposits = spl_instructions
                            .get(&ParsedSPLInstructionType::SplTokenTransfer)
                            .unwrap_or(&empty_vec)
                            .iter()
                            .filter_map(|transfer| match transfer {
                                ParsedSPLInstructionData::SplTokenTransfer {
                                    destination_address,
                                    amount,
                                    ..
                                } if destination_address == source => Some(*amount),
                                _ => None,
                            })
                            .try_fold(0u64, u64::checked_add)
                            .ok_or_else(|| {
                                KoraError::ValidationError(
                                    "Token deposits into unwrapped account overflow".to_string(),
                                )
                            })?;
                        flows.push((*source, AccountFlow::FullUnwrap { deposits }));
                        continue;
                    }
                };
                Self::add_outflow(&mut total, lamports, "SplTokenUnwrapLamports")?;
            }
        }

        let excess_withdrawals = spl_instructions
            .get(&ParsedSPLInstructionType::SplTokenWithdrawExcessLamports)
            .unwrap_or(&empty_vec);
        for instruction in excess_withdrawals {
            if let ParsedSPLInstructionData::SplTokenWithdrawExcessLamports {
                source,
                destination,
                owner,
                multisig_signers,
                ..
            } = instruction
            {
                if !Self::fee_payer_moves_lamports_out(
                    fee_payer_pubkey,
                    owner,
                    multisig_signers,
                    destination,
                ) {
                    continue;
                }
                flows.push((*source, AccountFlow::WithdrawExcess));
            }
        }

        let keys: Vec<_> = flows.iter().map(|(key, _)| *key).collect();
        let accounts = transaction.request_accounts.fetch(config, rpc_client, &keys).await?;
        for (account, flow) in flows {
            match flow {
                AccountFlow::NonceHandoff => {
                    let lamports = accounts.get(&account)?.map_or(0, |a| a.lamports);
                    Self::add_outflow(&mut total, lamports, "SystemAuthorizeNonceAccount")?;
                }
                AccountFlow::Close { inflow, label } => {
                    let lamports = accounts.require(&account)?.lamports;
                    if inflow {
                        Self::add_inflow(&mut total, lamports, label)?;
                    } else {
                        Self::add_outflow(&mut total, lamports, label)?;
                    }
                }
                AccountFlow::SetAuthority { clearing, is_2022 } => {
                    if !clearing {
                        Self::charge_handoff_deposits(
                            &account,
                            fee_payer_pubkey,
                            spl_instructions
                                .get(&ParsedSPLInstructionType::SplTokenTransfer)
                                .unwrap_or(&empty_vec),
                            &mut spl_token_outflows,
                        );
                    }
                    let Some(token_account) = accounts.get(&account)? else {
                        continue;
                    };
                    let state = TokenType::get_token_program_from_owner(&token_account.owner)?
                        .unpack_token_account(&token_account.data)
                        .map_err(|e| {
                            KoraError::TokenOperationError(format!(
                                "Failed to unpack token account {account}: {e}"
                            ))
                        })?;
                    if clearing && state.owner() == *fee_payer_pubkey {
                        continue;
                    }
                    Self::add_outflow(&mut total, token_account.lamports, "SplTokenSetAuthority")?;
                    let uncharged_amount = state.amount().saturating_sub(
                        Self::charged_amount_from(&spl_token_outflows, fee_payer_pubkey, &account),
                    );
                    if uncharged_amount > 0 {
                        spl_token_outflows.push(ParsedSPLInstructionData::SplTokenApprove {
                            amount: uncharged_amount,
                            owner: *fee_payer_pubkey,
                            multisig_signers: vec![],
                            mint: Some(state.mint()),
                            source_address: account,
                            is_2022,
                        });
                    }
                }
                AccountFlow::FullUnwrap { deposits } => {
                    let lamports =
                        accounts.get(&account)?.map_or(0, |a| a.lamports).saturating_add(deposits);
                    Self::add_outflow(&mut total, lamports, "SplTokenUnwrapLamports")?;
                }
                AccountFlow::WithdrawExcess => {
                    let Some(account) = accounts.get(&account)? else {
                        continue;
                    };
                    let rent_exempt_minimum = rpc_client
                        .get_minimum_balance_for_rent_exemption(account.data.len())
                        .await?;
                    Self::add_outflow(
                        &mut total,
                        account.lamports.saturating_sub(rent_exempt_minimum),
                        "SplTokenWithdrawExcessLamports",
                    )?;
                }
            }
        }

        let spl_value = if !spl_token_outflows.is_empty() {
            TokenUtil::spl_outflow_with_accounts(
                &spl_token_outflows,
                fee_payer_pubkey,
                rpc_client,
                config,
                &transaction.request_accounts,
            )
            .await?
        } else {
            0
        };

        Ok((total, spl_value))
    }

    fn fee_payer_moves_lamports_out(
        fee_payer: &Pubkey,
        owner: &Pubkey,
        multisig_signers: &[Pubkey],
        destination: &Pubkey,
    ) -> bool {
        IxUtils::fee_payer_signs(fee_payer, owner, multisig_signers) && destination != fee_payer
    }
}
