use std::{collections::HashSet, fmt::Display, str::FromStr};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey};
use solana_system_interface::{instruction::SystemInstruction, program::ID as SYSTEM_PROGRAM_ID};

use crate::{
    config::Config,
    constant::instruction_indexes::system_create_account_allow_prefund,
    error::KoraError,
    sanitize_error,
    transaction::{InstructionOrigin, VersionedTransactionResolved},
};

use super::{PluginExecutionContext, TransactionPlugin};

const REGISTRY_SEED: &[u8] = b"registry";
const REGISTRY_ACCOUNT_LEN: usize = 114;

const CREATE: u8 = 0;
const UPDATE: u8 = 1;
const CLOSE: u8 = 2;
const CREATE_DATA_LEN: usize = 1 + 32 + 16 + 32;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PqKeyRegistryConfig {
    pub program_id: String,
}

fn registry_program(config: &Config) -> Result<Pubkey, String> {
    let program_id =
        config.kora.plugins.pq_key_registry.as_ref().map_or("", |s| s.program_id.as_str());
    if program_id.is_empty() {
        return Err(
            "PqKeyRegistry plugin requires [kora.plugins.pq_key_registry] program_id".to_string()
        );
    }
    let program = Pubkey::from_str(program_id).map_err(|_| {
        format!("Invalid base58 pubkey format in [kora.plugins.pq_key_registry] program_id: '{program_id}'")
    })?;
    if program == SYSTEM_PROGRAM_ID {
        return Err(
            "PqKeyRegistry plugin: [kora.plugins.pq_key_registry] program_id is the System \
             program, the registry's placeholder ID before deployment"
                .to_string(),
        );
    }
    Ok(program)
}

fn registry_address(program: &Pubkey, wallet: &Pubkey) -> Pubkey {
    Pubkey::find_program_address(&[REGISTRY_SEED, wallet.as_ref()], program).0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Deposit { to: Pubkey, lamports: u64 },
    Create { wallet: Pubkey, registry: Pubkey },
}

impl Step {
    fn parse(
        instruction: &Instruction,
        program: &Pubkey,
        fee_payer: &Pubkey,
    ) -> Result<Self, String> {
        match instruction.program_id {
            SYSTEM_PROGRAM_ID => Self::deposit(instruction, fee_payer),
            id if id == *program => Self::create(instruction, program),
            id => Err(format!("program {id} is not part of a PQ Key Registry Create")),
        }
    }

    fn deposit(instruction: &Instruction, fee_payer: &Pubkey) -> Result<Self, String> {
        let Ok(SystemInstruction::Transfer { lamports }) = bincode::deserialize(&instruction.data)
        else {
            return Err("only a System Transfer from the fee payer is sponsored".to_string());
        };
        let [from, to] = instruction.accounts.as_slice() else {
            return Err("System Transfer must have exactly 2 accounts".to_string());
        };
        if from.pubkey != *fee_payer {
            return Err(format!("System Transfer from {} is not from the fee payer", from.pubkey));
        }
        Ok(Self::Deposit { to: to.pubkey, lamports })
    }

    fn create(instruction: &Instruction, program: &Pubkey) -> Result<Self, String> {
        match instruction.data.first() {
            Some(&CREATE) if instruction.data.len() == CREATE_DATA_LEN => {}
            Some(&CREATE) => {
                return Err(format!(
                    "Create data is {} bytes, expected {CREATE_DATA_LEN}",
                    instruction.data.len()
                ))
            }
            Some(&UPDATE) => return Err("registry Update is not sponsored".to_string()),
            Some(&CLOSE) => return Err("registry Close is not sponsored".to_string()),
            _ => return Err("unknown registry instruction".to_string()),
        }
        let [wallet, registry, system_program] = instruction.accounts.as_slice() else {
            return Err(format!(
                "Create has {} accounts, expected wallet, registry and System program",
                instruction.accounts.len()
            ));
        };
        if system_program.pubkey != SYSTEM_PROGRAM_ID {
            return Err(format!(
                "Create account 2 is {}, not the System program",
                system_program.pubkey
            ));
        }
        let expected = registry_address(program, &wallet.pubkey);
        if registry.pubkey != expected {
            return Err(format!(
                "Create registry {} is not the registry PDA {expected} of wallet {}",
                registry.pubkey, wallet.pubkey
            ));
        }
        Ok(Self::Create { wallet: wallet.pubkey, registry: registry.pubkey })
    }
}

struct Registration {
    wallet: Pubkey,
    deposit: Option<(usize, u64)>,
}

fn reject(index: usize, reason: impl Display) -> KoraError {
    KoraError::InvalidTransaction(format!(
        "Plugin pq_key_registry rejects instruction {index}: {reason}"
    ))
}

fn reject_transaction(reason: impl Display) -> KoraError {
    KoraError::InvalidTransaction(format!(
        "Plugin pq_key_registry rejects the transaction: {reason}"
    ))
}

pub(super) struct PqKeyRegistryPlugin;

impl PqKeyRegistryPlugin {
    fn parse_steps(
        transaction: &VersionedTransactionResolved,
        program: &Pubkey,
        fee_payer: &Pubkey,
    ) -> Result<Vec<Step>, KoraError> {
        transaction
            .instructions_with_origins()
            .filter(|(_, origin)| **origin == InstructionOrigin::TopLevel)
            .enumerate()
            .map(|(index, (instruction, _))| {
                Step::parse(instruction, program, fee_payer).map_err(|reason| reject(index, reason))
            })
            .collect()
    }

    fn judge_steps(steps: &[Step]) -> Result<Registration, KoraError> {
        let creates: Vec<(usize, Pubkey, Pubkey)> = steps
            .iter()
            .enumerate()
            .filter_map(|(index, step)| match *step {
                Step::Create { wallet, registry } => Some((index, wallet, registry)),
                Step::Deposit { .. } => None,
            })
            .collect();
        let [(create_index, wallet, registry)] = creates[..] else {
            return Err(reject_transaction(format!(
                "it needs exactly one registry Create, found {}",
                creates.len()
            )));
        };

        let mut deposit = None;
        for (index, step) in steps.iter().enumerate() {
            let Step::Deposit { to, lamports } = *step else {
                continue;
            };
            if deposit.is_some() {
                return Err(reject(index, "only one fee payer Transfer is sponsored"));
            }
            if index > create_index {
                return Err(reject(index, "the fee payer Transfer must come before Create"));
            }
            if to != registry {
                return Err(reject(
                    index,
                    format!("fee payer Transfer to {to} is not to the registry PDA {registry}"),
                ));
            }
            deposit = Some((index, lamports));
        }

        Ok(Registration { wallet, deposit })
    }

    fn judge_signers(
        transaction: &VersionedTransactionResolved,
        wallet: &Pubkey,
        fee_payer: &Pubkey,
    ) -> Result<(), KoraError> {
        if wallet == fee_payer {
            return Err(reject_transaction("the registering wallet is the fee payer"));
        }
        let message = &transaction.transaction.message;
        let signer_count = message.header().num_required_signatures as usize;
        let signers: HashSet<&Pubkey> =
            message.static_account_keys().iter().take(signer_count).collect();
        if signers != HashSet::from([fee_payer, wallet]) {
            return Err(reject_transaction(format!(
                "signers must be exactly the fee payer and the wallet {wallet}"
            )));
        }
        Ok(())
    }

    fn judge_inner_instructions(
        transaction: &VersionedTransactionResolved,
        program: &Pubkey,
    ) -> Result<(), KoraError> {
        let all_instructions = transaction.all_instructions();
        for (instruction, origin) in transaction.instructions_with_origins() {
            let InstructionOrigin::Inner { parent_index, caller_index } = origin else {
                continue;
            };
            let caller = caller_index.map(|caller| all_instructions[caller].program_id);
            let is_prefund = instruction.data.get(..4)
                == Some(&system_create_account_allow_prefund::DISCRIMINATOR.to_le_bytes()[..]);
            if instruction.program_id != SYSTEM_PROGRAM_ID
                || !is_prefund
                || caller != Some(*program)
            {
                let caller = caller.map_or("an unknown caller".to_string(), |c| c.to_string());
                return Err(reject(
                    *parent_index,
                    format!(
                        "CPI into {} from {caller}; only the registry's System \
                         CreateAccountAllowPrefund is allowed",
                        instruction.program_id
                    ),
                ));
            }
        }

        Ok(())
    }

    async fn judge_deposit(
        deposit: Option<(usize, u64)>,
        rpc_client: &RpcClient,
    ) -> Result<(), KoraError> {
        let Some((index, lamports)) = deposit else {
            return Ok(());
        };
        let rent = rpc_client
            .get_minimum_balance_for_rent_exemption(REGISTRY_ACCOUNT_LEN)
            .await
            .map_err(|e| {
                KoraError::RpcError(format!(
                    "Plugin pq_key_registry failed to get the registry rent: {}",
                    sanitize_error!(e)
                ))
            })?;
        if lamports > rent {
            return Err(reject(
                index,
                format!(
                    "fee payer Transfer of {lamports} lamports is more than the registry rent of \
                     {rent}"
                ),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl TransactionPlugin for PqKeyRegistryPlugin {
    async fn validate(
        &self,
        transaction: &VersionedTransactionResolved,
        config: &Config,
        rpc_client: &RpcClient,
        fee_payer: &Pubkey,
        _context: PluginExecutionContext,
    ) -> Result<(), KoraError> {
        let program = registry_program(config).map_err(KoraError::InternalServerError)?;
        let steps = Self::parse_steps(transaction, &program, fee_payer)?;
        Self::judge_inner_instructions(transaction, &program)?;
        let registration = Self::judge_steps(&steps)?;
        Self::judge_signers(transaction, &registration.wallet, fee_payer)?;
        Self::judge_deposit(registration.deposit, rpc_client).await
    }

    fn validate_config(&self, config: &Config) -> (Vec<String>, Vec<String>) {
        let mut errors = Vec::new();
        match registry_program(config) {
            Ok(program) => {
                for (name, program) in [("PQ Key Registry", program), ("System", SYSTEM_PROGRAM_ID)]
                {
                    if !config.validation.allowed_programs.contains(&program.to_string()) {
                        errors.push(format!(
                            "PqKeyRegistry plugin requires the {name} program ({program}) in \
                             allowed_programs"
                        ));
                    }
                }
            }
            Err(error) => errors.push(error),
        }

        let mut warnings = Vec::new();
        let usage_limit = &config.kora.usage_limit;
        if !usage_limit.enabled || usage_limit.rules.is_empty() {
            warnings.push(
                "PqKeyRegistry plugin without [kora.usage_limit] rules lets one client register \
                 any number of fresh wallets and Close each registry to collect its rent"
                    .to_string(),
            );
        }
        if !config.validation.fee_payer_policy.system.allow_transfer {
            warnings.push(
                "PqKeyRegistry plugin: [validation.fee_payer_policy.system] allow_transfer=false, \
                 so the fee payer cannot fund the registry rent"
                    .to_string(),
            );
        }
        if config.validation.max_priority_fee_lamports.is_none() {
            warnings.push(
                "PqKeyRegistry plugin needs max_allowed_lamports above the registry rent, and with \
                 [validation] max_priority_fee_lamports unset a sponsored transaction may spend up \
                 to that much on priority fees"
                    .to_string(),
            );
        }
        if config.validation.is_payment_required() {
            warnings.push(
                "PqKeyRegistry plugin admits only a fee payer System Transfer and a registry \
                 Create, so the payment a non-free [validation.price] model requires is rejected"
                    .to_string(),
            );
        }

        (errors, warnings)
    }
}

#[cfg(test)]
mod tests {
    use super::{super::TransactionPluginRunner, *};
    use crate::{
        config::{FeePayerPolicy, PluginsConfig, ProgramsConfig, TransactionPluginType},
        constant::instruction_indexes::system_create_account_allow_prefund::DISCRIMINATOR,
        fee::{
            fee::FeeConfigUtil,
            price::{PriceConfig, PriceModel},
        },
        tests::{common::RpcMockBuilder, config_mock::ConfigMockBuilder},
        transaction::TransactionUtil,
        usage_limit::UsageLimitRuleConfig,
        validator::transaction_validator::TransactionValidator,
    };
    use solana_client::rpc_request::RpcRequest;
    use solana_compute_budget_interface::ComputeBudgetInstruction;
    use solana_message::{AccountKeys, Message, VersionedMessage};
    use solana_sdk::{instruction::AccountMeta, transaction::VersionedTransaction};
    use solana_system_interface::instruction::{create_account, transfer, transfer_with_seed};
    use solana_transaction_status_client_types::{
        UiInstruction, UiParsedInstruction, UiPartiallyDecodedInstruction,
    };

    const RENT: u64 = 1_684_320;

    struct Fixture {
        config: Config,
        fee_payer: Pubkey,
        wallet: Pubkey,
        program: Pubkey,
    }

    impl Fixture {
        fn new() -> Self {
            let program = Pubkey::new_unique();
            let mut policy = FeePayerPolicy::default();
            policy.system.allow_transfer = true;
            let mut config = ConfigMockBuilder::new()
                .with_allowed_programs(vec![SYSTEM_PROGRAM_ID.to_string(), program.to_string()])
                .with_max_allowed_lamports(RENT)
                .with_fee_payer_policy(policy)
                .build();
            config.kora.plugins.enabled = vec![TransactionPluginType::PqKeyRegistry];
            config.kora.plugins.pq_key_registry =
                Some(PqKeyRegistryConfig { program_id: program.to_string() });
            Self { config, fee_payer: Pubkey::new_unique(), wallet: Pubkey::new_unique(), program }
        }

        fn registry(&self) -> Pubkey {
            registry_address(&self.program, &self.wallet)
        }

        fn deposit(&self, lamports: u64) -> Instruction {
            transfer(&self.fee_payer, &self.registry(), lamports)
        }

        fn create(&self) -> Instruction {
            registry_instruction(
                &self.program,
                [vec![CREATE], vec![1; 32], vec![2; 16], vec![3; 32]].concat(),
                vec![
                    AccountMeta::new_readonly(self.wallet, true),
                    AccountMeta::new(self.registry(), false),
                    AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
                ],
            )
        }

        fn create_with(&self, edit: impl FnOnce(&mut Instruction)) -> Instruction {
            let mut instruction = self.create();
            edit(&mut instruction);
            instruction
        }

        fn rpc_client(&self) -> std::sync::Arc<RpcClient> {
            RpcMockBuilder::new()
                .with_custom_mock(
                    RpcRequest::GetMinimumBalanceForRentExemption,
                    serde_json::json!(RENT),
                )
                .build()
        }

        async fn run_plugins(
            &self,
            transaction: &VersionedTransactionResolved,
            rpc_client: &RpcClient,
        ) -> Result<(), KoraError> {
            TransactionPluginRunner::from_config(&self.config)
                .run(
                    transaction,
                    &self.config,
                    rpc_client,
                    &self.fee_payer,
                    PluginExecutionContext::SignAndSendTransaction,
                )
                .await
        }

        async fn validate(&self, top_level: &[Instruction]) -> Result<(), KoraError> {
            self.validate_message(VersionedMessage::Legacy(Message::new(
                top_level,
                Some(&self.fee_payer),
            )))
            .await
        }

        async fn validate_message(&self, message: VersionedMessage) -> Result<(), KoraError> {
            let transaction =
                TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
            self.run_plugins(&transaction, &self.rpc_client()).await
        }
    }

    fn registry_instruction(
        program: &Pubkey,
        data: Vec<u8>,
        accounts: Vec<AccountMeta>,
    ) -> Instruction {
        Instruction { program_id: *program, accounts, data }
    }

    fn create_account_allow_prefund(new_account: &Pubkey, owner: &Pubkey) -> Instruction {
        Instruction {
            program_id: SYSTEM_PROGRAM_ID,
            accounts: vec![AccountMeta::new(*new_account, true)],
            data: bincode::serialize(&(DISCRIMINATOR, 0u64, REGISTRY_ACCOUNT_LEN as u64, *owner))
                .unwrap(),
        }
    }

    #[tokio::test]
    async fn accepts_registration_with_or_without_fee_payer_deposit() {
        let fixture = Fixture::new();

        fixture
            .validate(&[fixture.deposit(RENT), fixture.create()])
            .await
            .expect("a fee payer deposit of the registry rent then Create is sponsored");
        fixture
            .validate(&[fixture.deposit(RENT - 1), fixture.create()])
            .await
            .expect("a deposit of the rent shortfall of a partly funded registry is sponsored");
        fixture.validate(&[fixture.deposit(0), fixture.create()]).await.expect(
            "the zero deposit create_with_deposit sends for a fully funded registry is sponsored",
        );
        fixture
            .validate(&[fixture.create()])
            .await
            .expect("Create of an already funded registry is sponsored");
    }

    #[tokio::test]
    async fn rejects_everything_outside_one_registry_create() {
        let fixture = Fixture::new();
        let other = Pubkey::new_unique();
        let deposit = fixture.deposit(RENT);
        let create = fixture.create();
        let close = registry_instruction(
            &fixture.program,
            [vec![CLOSE], vec![4; 32]].concat(),
            vec![
                AccountMeta::new_readonly(fixture.wallet, true),
                AccountMeta::new(fixture.registry(), false),
                AccountMeta::new(other, false),
            ],
        );
        let fee_payer_registry = registry_address(&fixture.program, &fixture.fee_payer);
        let foreign_pda = registry_address(&Pubkey::new_unique(), &fixture.wallet);
        let mut transfer_three_accounts = deposit.clone();
        transfer_three_accounts.accounts.push(AccountMeta::new(other, false));

        let cases: Vec<(&str, Vec<Instruction>, String)> = vec![
            (
                "no Create",
                vec![deposit.clone()],
                "the transaction: it needs exactly one registry Create, found 0".to_string(),
            ),
            (
                "two Creates",
                vec![deposit.clone(), create.clone(), create.clone()],
                "the transaction: it needs exactly one registry Create, found 2".to_string(),
            ),
            (
                "short Create data",
                vec![fixture.create_with(|ix| {
                    ix.data.pop();
                })],
                "instruction 0: Create data is 80 bytes, expected 81".to_string(),
            ),
            (
                "long Create data",
                vec![fixture.create_with(|ix| ix.data.push(0))],
                "instruction 0: Create data is 82 bytes, expected 81".to_string(),
            ),
            (
                "Create missing the System program account",
                vec![fixture.create_with(|ix| {
                    ix.accounts.pop();
                })],
                "instruction 0: Create has 2 accounts".to_string(),
            ),
            (
                "Create with an extra account",
                vec![fixture.create_with(|ix| ix.accounts.push(AccountMeta::new(other, false)))],
                "instruction 0: Create has 4 accounts".to_string(),
            ),
            (
                "Create with a foreign System program account",
                vec![fixture
                    .create_with(|ix| ix.accounts[2] = AccountMeta::new_readonly(other, false))],
                format!("instruction 0: Create account 2 is {other}, not the System program"),
            ),
            (
                "registry that is not the wallet's PDA",
                vec![fixture.create_with(|ix| ix.accounts[1] = AccountMeta::new(other, false))],
                format!("instruction 0: Create registry {other} is not the registry PDA"),
            ),
            (
                "registry PDA under another program",
                vec![
                    fixture.create_with(|ix| ix.accounts[1] = AccountMeta::new(foreign_pda, false))
                ],
                format!("instruction 0: Create registry {foreign_pda} is not the registry PDA"),
            ),
            (
                "Update",
                vec![fixture.create_with(|ix| {
                    ix.data = [vec![UPDATE], vec![5; 112]].concat();
                })],
                "instruction 0: registry Update is not sponsored".to_string(),
            ),
            ("Close", vec![close], "instruction 0: registry Close is not sponsored".to_string()),
            (
                "unknown registry tag",
                vec![fixture.create_with(|ix| ix.data[0] = 3)],
                "instruction 0: unknown registry instruction".to_string(),
            ),
            (
                "empty registry data",
                vec![fixture.create_with(|ix| ix.data.clear())],
                "instruction 0: unknown registry instruction".to_string(),
            ),
            (
                "two fee payer Transfers",
                vec![deposit.clone(), deposit.clone(), create.clone()],
                "instruction 1: only one fee payer Transfer is sponsored".to_string(),
            ),
            (
                "Transfer after Create",
                vec![create.clone(), deposit.clone()],
                "instruction 1: the fee payer Transfer must come before Create".to_string(),
            ),
            (
                "Transfer to another account",
                vec![transfer(&fixture.fee_payer, &other, RENT), create.clone()],
                format!("instruction 0: fee payer Transfer to {other} is not to the registry PDA"),
            ),
            (
                "Transfer above the rent",
                vec![fixture.deposit(RENT + 1), create.clone()],
                format!(
                    "instruction 0: fee payer Transfer of {} lamports is more than the registry \
                     rent of {RENT}",
                    RENT + 1
                ),
            ),
            (
                "Transfer from the wallet",
                vec![transfer(&fixture.wallet, &fixture.registry(), RENT), create.clone()],
                format!(
                    "instruction 0: System Transfer from {} is not from the fee payer",
                    fixture.wallet
                ),
            ),
            (
                "Transfer with three accounts",
                vec![transfer_three_accounts, create.clone()],
                "instruction 0: System Transfer must have exactly 2 accounts".to_string(),
            ),
            (
                "fee payer CreateAccount",
                vec![
                    create_account(
                        &fixture.fee_payer,
                        &fixture.registry(),
                        RENT,
                        114,
                        &fixture.program,
                    ),
                    create.clone(),
                ],
                "instruction 0: only a System Transfer from the fee payer is sponsored".to_string(),
            ),
            (
                "TransferWithSeed",
                vec![
                    transfer_with_seed(
                        &other,
                        &fixture.fee_payer,
                        "seed".to_string(),
                        &SYSTEM_PROGRAM_ID,
                        &fixture.registry(),
                        RENT,
                    ),
                    create.clone(),
                ],
                "instruction 0: only a System Transfer from the fee payer is sponsored".to_string(),
            ),
            (
                "ComputeBudget",
                vec![
                    ComputeBudgetInstruction::set_compute_unit_limit(10_000),
                    deposit.clone(),
                    create.clone(),
                ],
                format!(
                    "instruction 0: program {} is not part",
                    solana_compute_budget_interface::ID
                ),
            ),
            (
                "foreign program",
                vec![
                    deposit.clone(),
                    create.clone(),
                    registry_instruction(&other, vec![CREATE], vec![]),
                ],
                format!("instruction 2: program {other} is not part"),
            ),
            (
                "Create on another registry program",
                vec![registry_instruction(&other, create.data.clone(), create.accounts.clone())],
                format!("instruction 0: program {other} is not part"),
            ),
            (
                "wallet is the fee payer",
                vec![fixture.create_with(|ix| {
                    ix.accounts[0] = AccountMeta::new_readonly(fixture.fee_payer, true);
                    ix.accounts[1] = AccountMeta::new(fee_payer_registry, false);
                })],
                "the transaction: the registering wallet is the fee payer".to_string(),
            ),
            (
                "wallet does not sign",
                vec![fixture.create_with(|ix| {
                    ix.accounts[0] = AccountMeta::new_readonly(fixture.wallet, false)
                })],
                format!(
                    "the transaction: signers must be exactly the fee payer and the wallet {}",
                    fixture.wallet
                ),
            ),
            (
                "extra signer",
                vec![fixture
                    .create_with(|ix| ix.accounts[1] = AccountMeta::new(fixture.registry(), true))],
                format!(
                    "the transaction: signers must be exactly the fee payer and the wallet {}",
                    fixture.wallet
                ),
            ),
        ];

        for (name, instructions, expected) in cases {
            let message = fixture
                .validate(&instructions)
                .await
                .expect_err(&format!("{name}: should be rejected"))
                .to_string();
            assert!(
                message.contains(&format!("Plugin pq_key_registry rejects {expected}")),
                "{name}: unexpected error: {message}"
            );
        }
    }

    #[tokio::test]
    async fn fails_closed_without_a_usable_program_id() {
        for (program_id, expected) in [
            (None, "requires [kora.plugins.pq_key_registry] program_id"),
            (Some(""), "requires [kora.plugins.pq_key_registry] program_id"),
            (Some("not-a-pubkey"), "program_id: 'not-a-pubkey'"),
            (Some("11111111111111111111111111111111"), "program_id is the System program"),
        ] {
            let mut fixture = Fixture::new();
            fixture.config.kora.plugins.pq_key_registry = program_id
                .map(|program_id| PqKeyRegistryConfig { program_id: program_id.to_string() });

            let error = fixture
                .validate(&[fixture.deposit(RENT), fixture.create()])
                .await
                .expect_err("no registry program, nothing is sponsored");

            assert!(
                matches!(&error, KoraError::InternalServerError(m) if m.contains(expected)),
                "{program_id:?}: {error}"
            );
        }
    }

    async fn validate_simulated(
        fixture: &Fixture,
        prefund_cpi: UiInstruction,
    ) -> Result<u64, KoraError> {
        let message = VersionedMessage::Legacy(Message::new(
            &[fixture.deposit(RENT), fixture.create()],
            Some(&fixture.fee_payer),
        ));
        let transaction = VersionedTransaction {
            signatures: vec![Default::default(); message.header().num_required_signatures as usize],
            message,
        };
        let rpc_client = RpcMockBuilder::new()
            .with_custom_mock(
                RpcRequest::GetMinimumBalanceForRentExemption,
                serde_json::json!(RENT),
            )
            .with_custom_mock(
                RpcRequest::SimulateTransaction,
                serde_json::json!({
                    "context": { "slot": 1 },
                    "value": {
                        "err": null,
                        "logs": [],
                        "accounts": null,
                        "unitsConsumed": 1000,
                        "innerInstructions": [{ "index": 1, "instructions": [prefund_cpi] }],
                    },
                }),
            )
            .build();

        let mut resolved = VersionedTransactionResolved::from_transaction(
            &transaction,
            &fixture.config,
            &rpc_client,
            false,
            None,
        )
        .await?;
        TransactionValidator::new(&fixture.config, fixture.fee_payer)?
            .validate_transaction(&fixture.config, &mut resolved, &rpc_client)
            .await?;
        fixture.run_plugins(&resolved, &rpc_client).await?;
        FeeConfigUtil::calculate_fee_payer_lamport_outflow(
            &fixture.fee_payer,
            &mut resolved,
            &rpc_client,
            &fixture.config,
        )
        .await
    }

    #[tokio::test]
    async fn simulated_create_account_allow_prefund_cpi_passes_validation_without_outflow() {
        let fixture = Fixture::new();
        let cpi = create_account_allow_prefund(&fixture.registry(), &fixture.program);
        let cpi_message = Message::new(std::slice::from_ref(&cpi), None);
        let parsed = solana_transaction_status::parse_instruction::parse(
            &SYSTEM_PROGRAM_ID,
            &cpi_message.instructions[0],
            &AccountKeys::new(&cpi_message.account_keys, None),
            Some(2),
        )
        .unwrap();
        assert_eq!(parsed.parsed["type"], "createAccountAllowPrefund");
        let partially_decoded = UiPartiallyDecodedInstruction {
            program_id: SYSTEM_PROGRAM_ID.to_string(),
            accounts: vec![fixture.registry().to_string()],
            data: bs58::encode(&cpi.data).into_string(),
            stack_height: Some(2),
        };

        for (form, cpi) in [
            ("jsonParsed", UiInstruction::Parsed(UiParsedInstruction::Parsed(parsed))),
            (
                "partially decoded",
                UiInstruction::Parsed(UiParsedInstruction::PartiallyDecoded(partially_decoded)),
            ),
        ] {
            let outflow = validate_simulated(&fixture, cpi)
                .await
                .unwrap_or_else(|e| panic!("{form}: registration should pass validation: {e}"));
            assert_eq!(outflow, RENT, "{form}: only the deposit leaves the fee payer");
        }
    }

    #[tokio::test]
    async fn rejects_inner_instructions_other_than_the_registry_prefund() {
        let fixture = Fixture::new();
        let registry = fixture.registry();
        let decoded = |program: Pubkey, accounts: &[Pubkey], data: &[u8], height: Option<u32>| {
            UiInstruction::Parsed(UiParsedInstruction::PartiallyDecoded(
                UiPartiallyDecodedInstruction {
                    program_id: program.to_string(),
                    accounts: accounts.iter().map(Pubkey::to_string).collect(),
                    data: bs58::encode(data).into_string(),
                    stack_height: height,
                },
            ))
        };
        let prefund = create_account_allow_prefund(&registry, &fixture.program);
        let transfer = transfer(&registry, &Pubkey::new_unique(), 1);

        for (case, cpi, culprit, caller) in [
            (
                "System Transfer",
                decoded(
                    SYSTEM_PROGRAM_ID,
                    &[registry, Pubkey::new_unique()],
                    &transfer.data,
                    Some(2),
                ),
                SYSTEM_PROGRAM_ID,
                fixture.program.to_string(),
            ),
            (
                "a registry CPI",
                decoded(fixture.program, &[registry], &prefund.data, Some(2)),
                fixture.program,
                fixture.program.to_string(),
            ),
            (
                "prefund with an unknown caller",
                decoded(SYSTEM_PROGRAM_ID, &[registry], &prefund.data, None),
                SYSTEM_PROGRAM_ID,
                "an unknown caller".to_string(),
            ),
        ] {
            let error = validate_simulated(&fixture, cpi).await.expect_err(case).to_string();
            assert!(
                error.contains(&format!(
                    "instruction 1: CPI into {culprit} from {caller}; only the registry's System \
                     CreateAccountAllowPrefund is allowed"
                )),
                "{case}: {error}"
            );
        }
    }

    #[derive(serde::Deserialize)]
    struct ClientFixture {
        program_id: String,
        fee_payer: String,
        rent: u64,
        deposit_transaction: String,
        zero_deposit_transaction: String,
    }

    #[tokio::test]
    async fn accepts_transactions_built_by_the_registry_client() {
        let client: ClientFixture =
            serde_json::from_str(include_str!("../tests/pq_key_registry_fixture.json")).unwrap();
        assert_eq!(client.rent, RENT);
        let message =
            |encoded: &str| TransactionUtil::decode_b64_transaction(encoded).unwrap().message;

        let mut sponsor = Fixture::new();
        sponsor.config.kora.plugins.pq_key_registry =
            Some(PqKeyRegistryConfig { program_id: client.program_id });
        sponsor.fee_payer = Pubkey::from_str(&client.fee_payer).unwrap();
        for encoded in [&client.deposit_transaction, &client.zero_deposit_transaction] {
            sponsor.validate_message(message(encoded)).await.unwrap();
        }

        sponsor.fee_payer = Pubkey::new_unique();
        let error = sponsor
            .validate_message(message(&client.deposit_transaction))
            .await
            .expect_err("a transfer from another fee payer is not sponsored")
            .to_string();
        assert!(
            error.contains(&format!(
                "instruction 0: System Transfer from {} is not from the fee payer",
                client.fee_payer
            )),
            "{error}"
        );
    }

    fn allowlist(programs: &[Pubkey]) -> ProgramsConfig {
        ProgramsConfig::Allowlist(programs.iter().map(Pubkey::to_string).collect())
    }

    fn sponsoring_config() -> (Config, Pubkey) {
        let fixture = Fixture::new();
        let mut config = fixture.config;
        config.kora.usage_limit.enabled = true;
        config.kora.usage_limit.rules =
            vec![UsageLimitRuleConfig::Transaction { max: 1, window_seconds: None }];
        config.validation.price = PriceConfig { model: PriceModel::Free };
        config.validation.max_priority_fee_lamports = Some(0);
        (config, fixture.program)
    }

    #[test]
    fn validate_config_reports_errors_and_warnings() {
        let (config, _) = sponsoring_config();
        assert_eq!(PqKeyRegistryPlugin.validate_config(&config), (vec![], vec![]));

        type Breakage = fn(&mut Config, Pubkey);
        let cases: [(Breakage, bool, &str); 11] = [
            (
                |c, _| c.kora.plugins.pq_key_registry = None,
                true,
                "requires [kora.plugins.pq_key_registry] program_id",
            ),
            (
                |c, _| c.kora.plugins.pq_key_registry.get_or_insert_default().program_id.clear(),
                true,
                "requires [kora.plugins.pq_key_registry] program_id",
            ),
            (
                |c, _| {
                    c.kora.plugins.pq_key_registry.get_or_insert_default().program_id =
                        "not-a-pubkey".to_string()
                },
                true,
                "program_id: 'not-a-pubkey'",
            ),
            (
                |c, _| {
                    c.kora.plugins.pq_key_registry.get_or_insert_default().program_id =
                        SYSTEM_PROGRAM_ID.to_string()
                },
                true,
                "program_id is the System program",
            ),
            (
                |c, _| c.validation.allowed_programs = allowlist(&[SYSTEM_PROGRAM_ID]),
                true,
                "requires the PQ Key Registry program",
            ),
            (
                |c, program| c.validation.allowed_programs = allowlist(&[program]),
                true,
                "requires the System program",
            ),
            (|c, _| c.kora.usage_limit.enabled = false, false, "[kora.usage_limit]"),
            (|c, _| c.kora.usage_limit.rules.clear(), false, "[kora.usage_limit]"),
            (
                |c, _| c.validation.fee_payer_policy.system.allow_transfer = false,
                false,
                "allow_transfer=false",
            ),
            (
                |c, _| c.validation.max_priority_fee_lamports = None,
                false,
                "max_priority_fee_lamports unset",
            ),
            (
                |c, _| c.validation.price = PriceConfig::default(),
                false,
                "non-free [validation.price]",
            ),
        ];
        for (index, (breakage, is_error, expected)) in cases.into_iter().enumerate() {
            let (mut config, program) = sponsoring_config();
            breakage(&mut config, program);

            let (errors, warnings) = PqKeyRegistryPlugin.validate_config(&config);

            let (hit, other) = if is_error { (&errors, &warnings) } else { (&warnings, &errors) };
            assert!(
                hit.len() == 1 && hit[0].contains(expected) && other.is_empty(),
                "case {index}: expected only {expected:?}, got {errors:?} {warnings:?}"
            );
        }
    }

    #[test]
    fn config_parses_and_rejects_unknown_fields() {
        let plugins: PluginsConfig = toml::from_str("enabled = [\"pq_key_registry\"]\n").unwrap();
        assert_eq!(plugins.enabled, vec![TransactionPluginType::PqKeyRegistry]);
        assert!(plugins.pq_key_registry.is_none());

        let plugins: PluginsConfig = toml::from_str("[pq_key_registry]\n").unwrap();
        let settings = plugins.pq_key_registry.expect("an empty section is still present");
        assert_eq!(settings.program_id, "");

        let program = Pubkey::new_unique().to_string();
        let plugins: PluginsConfig =
            toml::from_str(&format!("[pq_key_registry]\nprogram_id = \"{program}\"\n")).unwrap();
        assert_eq!(plugins.pq_key_registry.unwrap().program_id, program);

        assert!(toml::from_str::<PluginsConfig>("[pq_key_registry]\nprogram = \"x\"\n").is_err());
    }
}
