use std::{collections::HashSet, ops::RangeInclusive};

use async_trait::async_trait;
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_message::VersionedMessage;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey};
use solana_system_interface::{instruction::SystemInstruction, program::ID as SYSTEM_PROGRAM_ID};

use crate::{
    cache::CacheUtil,
    config::Config,
    error::KoraError,
    fee::price::PriceModel,
    token::token::TokenUtil,
    transaction::{InstructionOrigin, VersionedTransactionOps, VersionedTransactionResolved},
};

use super::{PluginExecutionContext, TransactionPlugin};

const VECTOR_PROGRAM_ID: Pubkey =
    solana_sdk::pubkey!("74mXFW7BSAAwc6zQC2uYKuDcWnz17HHXMWqLnEeg9BJv");

const ADVANCE: u8 = 0;
const PASSTHROUGH: u8 = 1;
const INITIALIZE: u8 = 2;

const PQC_SCHEMES: RangeInclusive<u8> = 4..=7;

// Vector account header: nonce (32), seed (32), created (8), scheme (1), bump (1),
// system_bump (1), pad (1).
const SCHEME_OFFSET: usize = 72;
const HEADER_LEN: usize = 76;

fn reject(reason: impl std::fmt::Display) -> KoraError {
    KoraError::InvalidTransaction(format!("Plugin vector_pqc_only: {reason}"))
}

pub(super) struct VectorPqcOnlyPlugin;

impl VectorPqcOnlyPlugin {
    fn validate_message(
        transaction: &VersionedTransactionResolved,
        fee_payer: &Pubkey,
    ) -> Result<Vec<Pubkey>, KoraError> {
        if !matches!(transaction.message, VersionedMessage::V1(_)) {
            return Err(reject("only V1 transactions are sponsored"));
        }
        let mut vector_instructions = Vec::new();
        let mut other_instructions = Vec::new();
        for (index, (instruction, origin)) in transaction.instructions_with_origins().enumerate() {
            if !matches!(origin, InstructionOrigin::TopLevel) {
                continue;
            }
            if instruction.program_id == VECTOR_PROGRAM_ID {
                vector_instructions.push((index, instruction));
            } else {
                other_instructions.push((index, instruction));
            }
        }

        let (_, first) =
            vector_instructions.first().ok_or_else(|| reject("no Vector instruction"))?;
        let discriminator = |instruction: &Instruction| instruction.data.first().copied();
        let is_usage = |instruction: &Instruction| {
            matches!(discriminator(instruction), Some(ADVANCE | PASSTHROUGH))
        };
        let reject_other = |index: usize, instruction: &Instruction, shape: &str| {
            reject(format!(
                "top-level instruction {index} calls {}, not allowed in {shape}",
                instruction.program_id
            ))
        };

        match discriminator(first) {
            Some(INITIALIZE) => {
                if vector_instructions.iter().any(|(_, ix)| discriminator(ix) != Some(INITIALIZE)) {
                    return Err(reject("a signup may hold only Vector Initialize"));
                }
                if let Some((index, instruction)) =
                    other_instructions.iter().find(|(_, ix)| !Self::is_signup_payment(ix))
                {
                    return Err(reject_other(*index, instruction, "a signup"));
                }
                Self::validate_signup(transaction, &vector_instructions, fee_payer)?;
                Ok(vec![])
            }
            Some(ADVANCE | PASSTHROUGH) => {
                if transaction.signer_pubkeys() != [*fee_payer] {
                    return Err(reject("the fee payer must be the only signer of a usage"));
                }
                if !vector_instructions.iter().all(|(_, ix)| is_usage(ix)) {
                    return Err(reject("a usage may hold only Vector Advance and Passthrough"));
                }
                if let Some((index, instruction)) = other_instructions.first() {
                    return Err(reject_other(*index, instruction, "a usage"));
                }
                let instructions: Vec<_> = vector_instructions.iter().map(|(_, ix)| *ix).collect();
                Self::usage_vector_accounts(&instructions, fee_payer)
            }
            _ => Err(reject("only Vector Initialize, Advance and Passthrough are sponsored")),
        }
    }

    fn is_signup_payment(instruction: &Instruction) -> bool {
        use spl_token_2022_interface::instruction::TokenInstruction as Token2022Instruction;
        use spl_token_interface::instruction::TokenInstruction;

        if instruction.program_id == spl_token_interface::id() {
            matches!(
                TokenInstruction::unpack(&instruction.data),
                Ok(TokenInstruction::TransferChecked { .. })
            )
        } else if instruction.program_id == spl_token_2022_interface::id() {
            matches!(
                Token2022Instruction::unpack(&instruction.data),
                Ok(Token2022Instruction::TransferChecked { .. })
            )
        } else {
            TokenUtil::parse_ata_creation_instruction(instruction).is_some()
        }
    }

    fn validate_signup(
        transaction: &VersionedTransactionResolved,
        instructions: &[(usize, &Instruction)],
        fee_payer: &Pubkey,
    ) -> Result<(), KoraError> {
        let mut created = HashSet::new();
        for (index, instruction) in instructions {
            let vector = instruction
                .accounts
                .get(1)
                .map(|meta| meta.pubkey)
                .ok_or_else(|| reject("Initialize is missing its Vector account"))?;
            match instruction.data.get(1) {
                None => {
                    if !created.contains(&vector) {
                        return Err(reject(format!(
                            "Initialize grow for {vector} has no earlier PQC Initialize"
                        )));
                    }
                }
                Some(scheme) if PQC_SCHEMES.contains(scheme) => {
                    if !Self::fee_payer_creates(transaction, *index, fee_payer, &vector) {
                        return Err(reject(format!(
                            "Initialize {index} must create {vector} with a fee payer System \
                             CreateAccount (prefunded addresses are not sponsored)"
                        )));
                    }
                    created.insert(vector);
                }
                Some(scheme) => {
                    return Err(reject(format!(
                        "Initialize registers scheme {scheme}, only PQC schemes 4 to 7 are sponsored"
                    )));
                }
            }
        }
        Ok(())
    }

    fn fee_payer_creates(
        transaction: &VersionedTransactionResolved,
        parent: usize,
        fee_payer: &Pubkey,
        vector: &Pubkey,
    ) -> bool {
        transaction.instructions_with_origins().any(|(instruction, origin)| {
            matches!(origin, InstructionOrigin::Inner { parent_index, .. } if *parent_index == parent)
                && instruction.program_id == SYSTEM_PROGRAM_ID
                && matches!(
                    bincode::deserialize::<SystemInstruction>(&instruction.data),
                    Ok(SystemInstruction::CreateAccount { owner, .. }) if owner == VECTOR_PROGRAM_ID
                )
                && instruction.accounts.first().map(|meta| meta.pubkey) == Some(*fee_payer)
                && instruction.accounts.get(1).map(|meta| meta.pubkey) == Some(*vector)
        })
    }

    fn usage_vector_accounts(
        instructions: &[&Instruction],
        fee_payer: &Pubkey,
    ) -> Result<Vec<Pubkey>, KoraError> {
        let mut vectors = Vec::new();
        for instruction in instructions {
            // Passthrough forwards each listed account's signer flag into its CPIs, so the fee
            // payer listed there would sign whatever the client wraps.
            if instruction.accounts.iter().any(|meta| meta.pubkey == *fee_payer) {
                return Err(reject("the fee payer may not be listed in Advance or Passthrough"));
            }
            let signers = match instruction.data.first() {
                Some(&ADVANCE) => instruction
                    .accounts
                    .split_last()
                    .map(|(_, vectors)| vectors)
                    .filter(|vectors| !vectors.is_empty()),
                _ => instruction
                    .data
                    .get(1)
                    .filter(|count| **count > 0)
                    .and_then(|count| instruction.accounts.get(1..=usize::from(*count))),
            }
            .ok_or_else(|| reject("malformed Advance or Passthrough account list"))?;
            vectors.extend(signers.iter().map(|meta| meta.pubkey));
        }
        let mut seen = HashSet::new();
        vectors.retain(|vector| seen.insert(*vector));
        Ok(vectors)
    }

    async fn validate_schemes(
        config: &Config,
        rpc_client: &RpcClient,
        vectors: &[Pubkey],
    ) -> Result<(), KoraError> {
        let accounts = CacheUtil::get_multiple_accounts(config, rpc_client, vectors).await?;
        for (vector, account) in vectors.iter().zip(accounts) {
            if account.owner != VECTOR_PROGRAM_ID || account.data.len() < HEADER_LEN {
                return Err(reject(format!("{vector} is not a Vector account")));
            }
            let scheme = account.data[SCHEME_OFFSET];
            if !PQC_SCHEMES.contains(&scheme) {
                return Err(reject(format!(
                    "Vector account {vector} uses scheme {scheme}, only PQC schemes 4 to 7 are \
                     sponsored"
                )));
            }
        }
        Ok(())
    }
}

#[async_trait]
impl TransactionPlugin for VectorPqcOnlyPlugin {
    async fn validate(
        &self,
        transaction: &VersionedTransactionResolved,
        config: &Config,
        rpc_client: &RpcClient,
        fee_payer: &Pubkey,
        _context: PluginExecutionContext,
    ) -> Result<(), KoraError> {
        let vectors = Self::validate_message(transaction, fee_payer)?;
        Self::validate_schemes(config, rpc_client, &vectors).await
    }

    fn validate_config(&self, config: &Config) -> (Vec<String>, Vec<String>) {
        let mut errors = Vec::new();
        if !config.validation.allowed_programs.contains(&VECTOR_PROGRAM_ID.to_string()) {
            errors.push(format!(
                "VectorPqcOnly plugin requires {VECTOR_PROGRAM_ID} in allowed_programs"
            ));
        }

        let mut warnings = vec![format!(
            "VectorPqcOnly plugin is an experimental example for {VECTOR_PROGRAM_ID}, a devnet \
             Vector fork whose upgrade authority the fee payer trusts. Do not use it in production"
        )];
        let system = &config.validation.fee_payer_policy.system;
        if !system.allow_create_account || !system.allow_transfer {
            warnings.push(
                "VectorPqcOnly plugin rejects every signup unless \
                 [validation.fee_payer_policy.system] allows both allow_create_account and \
                 allow_transfer"
                    .to_string(),
            );
        }
        if matches!(
            config.validation.price.model,
            PriceModel::Free | PriceModel::Fixed { strict: false, .. }
        ) {
            warnings.push(
                "VectorPqcOnly plugin with free or non-strict fixed pricing: signup rent is \
                 recoverable through Vector Close, so each signup can hand out up to \
                 max_allowed_lamports. Use margin pricing"
                    .to_string(),
            );
        }
        (errors, warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        constant::instruction_indexes::system_create_account_allow_prefund::DISCRIMINATOR,
        tests::{
            account_mock::AccountMockBuilder, common::RpcMockBuilder,
            config_mock::ConfigMockBuilder,
        },
        transaction::TransactionUtil,
    };
    use solana_compute_budget_interface::ComputeBudgetInstruction;
    use solana_message::{v1, Message};
    use solana_sdk::{account::Account, hash::Hash, instruction::AccountMeta, sysvar};
    use solana_system_interface::instruction::{allocate, assign, create_account, transfer};
    use spl_associated_token_account_interface::{
        address::{get_associated_token_address, get_associated_token_address_with_program_id},
        instruction::{
            create_associated_token_account, create_associated_token_account_idempotent,
            recover_nested,
        },
        program::ID as ATA_PROGRAM_ID,
    };
    use std::sync::Arc;

    const FALCON512: u8 = 4;
    const MLDSA44: u8 = 5;
    const MEMO_PROGRAM_ID: Pubkey =
        solana_sdk::pubkey!("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

    fn initialize(payer: &Pubkey, vector: &Pubkey, scheme: u8) -> Instruction {
        Instruction {
            program_id: VECTOR_PROGRAM_ID,
            accounts: vec![
                AccountMeta::new(*payer, true),
                AccountMeta::new(*vector, false),
                AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
            ],
            data: vec![INITIALIZE, scheme, 0xAA, 0xBB],
        }
    }

    fn grow(payer: &Pubkey, vector: &Pubkey) -> Instruction {
        let mut instruction = initialize(payer, vector, MLDSA44);
        instruction.data.truncate(1);
        instruction
    }

    fn advance(vector: &Pubkey) -> Instruction {
        let mut data = vec![ADVANCE];
        data.extend_from_slice(&u64::MAX.to_le_bytes());
        data.extend_from_slice(&[7; 64]);
        Instruction {
            program_id: VECTOR_PROGRAM_ID,
            accounts: vec![
                AccountMeta::new(*vector, false),
                AccountMeta::new_readonly(sysvar::instructions::ID, false),
            ],
            data,
        }
    }

    fn passthrough(vector: &Pubkey, inner: &Instruction) -> Instruction {
        let mut accounts = vec![
            AccountMeta::new_readonly(sysvar::instructions::ID, false),
            AccountMeta::new_readonly(*vector, false),
            AccountMeta::new_readonly(inner.program_id, false),
        ];
        accounts.extend(inner.accounts.iter().cloned().map(|mut meta| {
            meta.is_signer &= meta.pubkey != *vector;
            meta
        }));
        let mut data = vec![PASSTHROUGH, 1, 0, 1, inner.accounts.len() as u8];
        data.extend_from_slice(&(inner.data.len() as u16).to_le_bytes());
        data.extend_from_slice(&inner.data);
        Instruction { program_id: VECTOR_PROGRAM_ID, accounts, data }
    }

    fn memo(signer: &Pubkey) -> Instruction {
        Instruction {
            program_id: MEMO_PROGRAM_ID,
            accounts: vec![AccountMeta::new_readonly(*signer, true)],
            data: b"hello from a PQC key".to_vec(),
        }
    }

    fn vector_account(scheme: u8) -> Account {
        let mut data = vec![0; HEADER_LEN + 32];
        data[SCHEME_OFFSET] = scheme;
        AccountMockBuilder::new().with_owner(VECTOR_PROGRAM_ID).with_data(data).build()
    }

    fn with_inner(
        mut transaction: VersionedTransactionResolved,
        parent: usize,
        inner: Instruction,
    ) -> VersionedTransactionResolved {
        transaction.push_inner_instruction(parent, Some(parent), inner).unwrap();
        transaction
    }

    fn with(mut instructions: Vec<Instruction>, extra: Instruction) -> Vec<Instruction> {
        instructions.push(extra);
        instructions
    }

    struct Fixture {
        fee_payer: Pubkey,
        vector: Pubkey,
        system_pda: Pubkey,
        wallet: Pubkey,
        usdc_mint: Pubkey,
        config: Config,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                fee_payer: Pubkey::new_unique(),
                vector: Pubkey::new_unique(),
                system_pda: Pubkey::new_unique(),
                wallet: Pubkey::new_unique(),
                usdc_mint: Pubkey::new_unique(),
                config: ConfigMockBuilder::new()
                    .with_allowed_programs(vec![VECTOR_PROGRAM_ID.to_string()])
                    .build(),
            }
        }

        fn wallet_usdc(&self) -> Pubkey {
            get_associated_token_address(&self.wallet, &self.usdc_mint)
        }

        fn kora_usdc(&self) -> Pubkey {
            get_associated_token_address(&self.fee_payer, &self.usdc_mint)
        }

        fn ata_create(&self, token_program: &Pubkey, idempotent: bool) -> Instruction {
            let create = if idempotent {
                create_associated_token_account_idempotent
            } else {
                create_associated_token_account
            };
            create(&self.fee_payer, &self.system_pda, &self.usdc_mint, token_program)
        }

        fn usdc_payment(
            &self,
            token_program: &Pubkey,
            ata_create: Instruction,
        ) -> Vec<Instruction> {
            let pda_usdc = get_associated_token_address_with_program_id(
                &self.system_pda,
                &self.usdc_mint,
                token_program,
            );
            let pay = |destination: &Pubkey| {
                spl_token_2022_interface::instruction::transfer_checked(
                    token_program,
                    &self.wallet_usdc(),
                    &self.usdc_mint,
                    destination,
                    &self.wallet,
                    &[],
                    1_000_000,
                    6,
                )
                .unwrap()
            };
            vec![ata_create, pay(&pda_usdc), pay(&self.kora_usdc())]
        }

        fn usage(&self) -> Vec<Instruction> {
            vec![advance(&self.vector), passthrough(&self.vector, &memo(&self.vector))]
        }

        fn v1(&self, instructions: &[Instruction]) -> VersionedTransactionResolved {
            let config = v1::TransactionConfig::empty()
                .with_compute_unit_limit(1_400_000)
                .with_loaded_accounts_data_size_limit(64 * 1024);
            let message = v1::Message::try_compile_with_config(
                &self.fee_payer,
                instructions,
                Hash::new_unique(),
                config,
            )
            .unwrap();
            TransactionUtil::new_unsigned_versioned_transaction_resolved(VersionedMessage::V1(
                message,
            ))
            .unwrap()
        }

        fn creates(&self, vector: &Pubkey) -> Instruction {
            create_account(&self.fee_payer, vector, 1_000_000, 3_000, &VECTOR_PROGRAM_ID)
        }

        fn signup(&self, instructions: &[Instruction]) -> VersionedTransactionResolved {
            with_inner(self.v1(instructions), 0, self.creates(&self.vector))
        }

        async fn validate(
            &self,
            transaction: &VersionedTransactionResolved,
            accounts: Vec<Account>,
        ) -> Result<(), KoraError> {
            let rpc_client: Arc<RpcClient> = RpcMockBuilder::new()
                .with_multiple_accounts_info(accounts.into_iter().map(Some).collect())
                .build();
            VectorPqcOnlyPlugin
                .validate(
                    transaction,
                    &self.config,
                    &rpc_client,
                    &self.fee_payer,
                    PluginExecutionContext::SignAndSendTransaction,
                )
                .await
        }
    }

    #[tokio::test]
    async fn accepts_sponsored_shapes() {
        let f = Fixture::new();
        let (payer, vector) = (f.fee_payer, f.vector);
        let other = Pubkey::new_unique();
        let pqc = vector_account(MLDSA44);
        let mldsa = vec![
            initialize(&payer, &vector, MLDSA44),
            grow(&payer, &vector),
            grow(&payer, &vector),
        ];

        let mut cases = vec![
            ("Falcon-512 signup", f.signup(&[initialize(&payer, &vector, FALCON512)]), vec![]),
            ("ML-DSA-44 signup with two grows", f.signup(&mldsa), vec![]),
            (
                "usage of two Vector accounts",
                f.v1(&[advance(&vector), passthrough(&other, &memo(&other))]),
                vec![pqc.clone(), pqc],
            ),
        ];
        for token_program in [spl_token_interface::id(), spl_token_2022_interface::id()] {
            for idempotent in [true, false] {
                let mut instructions = mldsa.clone();
                instructions.extend(
                    f.usdc_payment(&token_program, f.ata_create(&token_program, idempotent)),
                );
                cases.push(("signup paid in USDC", f.signup(&instructions), vec![]));
            }
        }
        let mut empty_data_create = f.ata_create(&spl_token_interface::id(), false);
        empty_data_create.data.clear();
        let mut instructions = vec![initialize(&payer, &vector, FALCON512)];
        instructions.extend(f.usdc_payment(&spl_token_interface::id(), empty_data_create));
        cases.push(("signup with an empty-data ATA Create", f.signup(&instructions), vec![]));
        for scheme in PQC_SCHEMES {
            cases.push(("usage", f.v1(&f.usage()), vec![vector_account(scheme)]));
        }

        for (name, transaction, accounts) in cases {
            f.validate(&transaction, accounts)
                .await
                .unwrap_or_else(|e| panic!("{name} must be sponsored: {e}"));
        }
    }

    #[tokio::test]
    async fn rejects_unsponsored_transactions() {
        let f = Fixture::new();
        let (payer, vector, wallet) = (f.fee_payer, f.vector, f.wallet);
        let other = Pubkey::new_unique();
        let token = spl_token_interface::id();
        let falcon = initialize(&payer, &vector, FALCON512);
        let pqc = vector_account(MLDSA44);
        let must_create = format!("must create {vector} with a fee payer System CreateAccount");
        let grow_error = format!("grow for {vector} has no earlier PQC Initialize");
        let listed_error = "fee payer may not be listed in Advance or Passthrough".to_string();

        let mut foreign = vector_account(MLDSA44);
        foreign.owner = Pubkey::new_unique();
        let mut short = vector_account(MLDSA44);
        short.data.truncate(SCHEME_OFFSET);
        let mut allow_prefund = create_account(&payer, &vector, 1, 3_000, &VECTOR_PROGRAM_ID);
        allow_prefund.data[..4].copy_from_slice(&DISCRIMINATOR.to_le_bytes());
        let mut prefunded = f.v1(&[initialize(&payer, &vector, MLDSA44)]);
        for inner in [
            transfer(&payer, &vector, 1),
            allocate(&vector, 3_000),
            assign(&vector, &VECTOR_PROGRAM_ID),
        ] {
            prefunded = with_inner(prefunded, 0, inner);
        }
        let mut fee_payer_in_advance = f.usage();
        fee_payer_in_advance[0].accounts.insert(1, AccountMeta::new(payer, false));
        let mut extra_signer = f.usage();
        extra_signer[1].accounts.push(AccountMeta::new_readonly(Pubkey::new_unique(), true));
        let legacy = TransactionUtil::new_unsigned_versioned_transaction_resolved(
            VersionedMessage::Legacy(Message::new(&f.usage(), Some(&payer))),
        )
        .unwrap();
        let close = spl_token_interface::instruction::close_account(
            &token,
            &f.wallet_usdc(),
            &wallet,
            &wallet,
            &[],
        )
        .unwrap();
        let mut plain_transfer = spl_token_interface::instruction::transfer(
            &token,
            &f.wallet_usdc(),
            &f.kora_usdc(),
            &wallet,
            &[],
            1_000_000,
        )
        .unwrap();

        let mut cases: Vec<(&str, VersionedTransactionResolved, Vec<Account>, String)> = vec![
            ("legacy transaction", legacy, vec![], "only V1 transactions".into()),
            (
                "compute budget instruction",
                f.signup(&[ComputeBudgetInstruction::set_compute_unit_limit(1), falcon.clone()]),
                vec![],
                format!("instruction 0 calls {}", solana_compute_budget_interface::id()),
            ),
            (
                "payment without Initialize",
                f.v1(&f.usdc_payment(&token, f.ata_create(&token, true))),
                vec![],
                "no Vector instruction".into(),
            ),
            (
                "token CloseAccount in signup",
                f.signup(&with(vec![falcon.clone()], close)),
                vec![],
                format!("instruction 1 calls {token}, not allowed in a signup"),
            ),
            (
                "ATA RecoverNested in signup",
                f.signup(&with(
                    vec![falcon.clone()],
                    recover_nested(&wallet, &f.usdc_mint, &other, &token),
                )),
                vec![],
                format!("instruction 1 calls {ATA_PROGRAM_ID}, not allowed in a signup"),
            ),
            (
                "fee payer System transfer in signup",
                f.signup(&with(vec![falcon.clone()], transfer(&payer, &other, 1_000_000))),
                vec![],
                format!("instruction 1 calls {SYSTEM_PROGRAM_ID}, not allowed in a signup"),
            ),
            (
                "grow only",
                f.v1(&[grow(&payer, &vector), grow(&payer, &vector)]),
                vec![],
                grow_error.clone(),
            ),
            (
                "grow for another account",
                with_inner(
                    f.v1(&[initialize(&payer, &other, MLDSA44), grow(&payer, &vector)]),
                    0,
                    f.creates(&other),
                ),
                vec![],
                grow_error.clone(),
            ),
            (
                "grow before its Initialize",
                with_inner(
                    f.v1(&[grow(&payer, &vector), initialize(&payer, &vector, MLDSA44)]),
                    1,
                    f.creates(&vector),
                ),
                vec![],
                grow_error,
            ),
            ("prefunded Vector address", prefunded, vec![], must_create.clone()),
            (
                "CreateAccount funded by the wallet",
                with_inner(
                    f.v1(std::slice::from_ref(&falcon)),
                    0,
                    create_account(&wallet, &vector, 1, 3_000, &VECTOR_PROGRAM_ID),
                ),
                vec![],
                must_create.clone(),
            ),
            (
                "CreateAccount of another address",
                with_inner(f.v1(std::slice::from_ref(&falcon)), 0, f.creates(&other)),
                vec![],
                must_create.clone(),
            ),
            (
                "CreateAccount owned by another program",
                with_inner(
                    f.v1(std::slice::from_ref(&falcon)),
                    0,
                    create_account(&payer, &vector, 1, 3_000, &Pubkey::new_unique()),
                ),
                vec![],
                must_create.clone(),
            ),
            (
                "CreateAccountAllowPrefund",
                with_inner(f.v1(std::slice::from_ref(&falcon)), 0, allow_prefund),
                vec![],
                must_create,
            ),
            (
                "second Initialize not created",
                with_inner(
                    f.v1(&[initialize(&payer, &other, FALCON512), falcon.clone()]),
                    0,
                    f.creates(&other),
                ),
                vec![],
                format!("Initialize 1 must create {vector}"),
            ),
            (
                "CreateAccount under another Initialize",
                with_inner(
                    with_inner(
                        f.v1(&[initialize(&payer, &other, FALCON512), falcon.clone()]),
                        0,
                        f.creates(&vector),
                    ),
                    1,
                    f.creates(&other),
                ),
                vec![],
                format!("Initialize 0 must create {other}"),
            ),
            (
                "signup followed by usage",
                f.v1(&[falcon.clone(), advance(&vector)]),
                vec![],
                "a signup may hold only Vector Initialize".into(),
            ),
            (
                "usage followed by signup",
                f.v1(&[advance(&vector), falcon.clone()]),
                vec![],
                "a usage may hold only Vector Advance and Passthrough".into(),
            ),
            (
                "extra signer in usage",
                f.v1(&extra_signer),
                vec![pqc.clone()],
                "only signer of a usage".into(),
            ),
            (
                "memo next to usage",
                f.v1(&with(
                    f.usage(),
                    Instruction::new_with_bytes(MEMO_PROGRAM_ID, b"unsponsored", vec![]),
                )),
                vec![pqc.clone()],
                format!("instruction 2 calls {MEMO_PROGRAM_ID}, not allowed in a usage"),
            ),
            (
                "Passthrough wrapping a fee payer transfer",
                f.v1(&[advance(&vector), passthrough(&vector, &transfer(&payer, &other, 1))]),
                vec![pqc.clone()],
                listed_error.clone(),
            ),
            (
                "fee payer in the Advance account list",
                f.v1(&fee_payer_in_advance),
                vec![pqc.clone()],
                listed_error,
            ),
            (
                "account not owned by Vector",
                f.v1(&f.usage()),
                vec![foreign],
                "is not a Vector account".into(),
            ),
            (
                "account shorter than the header",
                f.v1(&f.usage()),
                vec![short],
                "is not a Vector account".into(),
            ),
            (
                "second Vector account classical",
                f.v1(&[advance(&vector), passthrough(&other, &memo(&other))]),
                vec![pqc.clone(), vector_account(1)],
                format!("Vector account {other} uses scheme 1"),
            ),
        ];
        let mut advance_without_vector = advance(&vector);
        advance_without_vector.accounts.remove(0);
        let mut no_signers = passthrough(&vector, &memo(&vector));
        no_signers.data[1] = 0;
        let mut too_many_signers = passthrough(&vector, &memo(&vector));
        too_many_signers.data[1] = u8::MAX;
        for (name, instruction) in [
            ("Advance without a Vector account", advance_without_vector),
            ("Passthrough with no signers", no_signers),
            ("Passthrough with more signers than accounts", too_many_signers),
        ] {
            cases.push((
                name,
                f.v1(&[instruction]),
                vec![pqc.clone()],
                "malformed Advance or Passthrough".into(),
            ));
        }
        for token_program in [token, spl_token_2022_interface::id()] {
            plain_transfer.program_id = token_program;
            cases.push((
                "plain token Transfer in signup",
                f.signup(&with(vec![falcon.clone()], plain_transfer.clone())),
                vec![],
                format!("instruction 1 calls {token_program}, not allowed in a signup"),
            ));
        }
        for scheme in [1, 2, 3] {
            cases.push((
                "classical signup",
                f.v1(&[initialize(&payer, &vector, scheme)]),
                vec![],
                format!("Initialize registers scheme {scheme}"),
            ));
            cases.push((
                "classical usage",
                f.v1(&f.usage()),
                vec![vector_account(scheme)],
                format!("uses scheme {scheme}"),
            ));
        }

        for (name, transaction, accounts, expected) in cases {
            let message = f
                .validate(&transaction, accounts)
                .await
                .expect_err(&format!("{name} must be rejected"))
                .to_string();
            assert!(
                message.contains("Plugin vector_pqc_only") && message.contains(&expected),
                "{name}: expected {expected:?}, got {message:?}"
            );
        }
    }

    #[test]
    fn validate_config_reports_unusable_and_risky_setups() {
        let trust =
            |w: &String| w.contains(&VECTOR_PROGRAM_ID.to_string()) && w.contains("production");
        let policy = |w: &String| w.contains("rejects every signup");
        let rent = |w: &String| w.contains("Vector Close");
        let fixed = |strict| PriceModel::Fixed { amount: 1, token: "USDC".to_string(), strict };
        let margin = PriceModel::Margin { margin: 0.0 };
        let cases = [
            (VECTOR_PROGRAM_ID, margin.clone(), (true, true), false, false, false),
            (VECTOR_PROGRAM_ID, fixed(true), (true, true), false, false, false),
            (VECTOR_PROGRAM_ID, fixed(false), (true, true), false, false, true),
            (VECTOR_PROGRAM_ID, PriceModel::Free, (true, true), false, false, true),
            (VECTOR_PROGRAM_ID, margin.clone(), (false, true), false, true, false),
            (VECTOR_PROGRAM_ID, margin.clone(), (true, false), false, true, false),
            (SYSTEM_PROGRAM_ID, margin, (true, true), true, false, false),
        ];
        for (program, model, (create, transfer), expect_error, expect_policy, expect_rent) in cases
        {
            let mut fee_payer_policy = crate::config::FeePayerPolicy::default();
            fee_payer_policy.system.allow_create_account = create;
            fee_payer_policy.system.allow_transfer = transfer;
            let config = ConfigMockBuilder::new()
                .with_allowed_programs(vec![program.to_string()])
                .with_price_model(model.clone())
                .with_fee_payer_policy(fee_payer_policy)
                .build();
            let (errors, warnings) = VectorPqcOnlyPlugin.validate_config(&config);
            let case = format!("{program} {model:?} create={create} transfer={transfer}");
            assert_eq!(!errors.is_empty(), expect_error, "{case}: {errors:?}");
            assert!(warnings.iter().any(trust), "{case}: {warnings:?}");
            assert_eq!(warnings.iter().any(policy), expect_policy, "{case}: {warnings:?}");
            assert_eq!(warnings.iter().any(rent), expect_rent, "{case}: {warnings:?}");
        }
    }
}
