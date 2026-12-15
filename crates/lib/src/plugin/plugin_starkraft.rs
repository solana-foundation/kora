use std::{
    borrow::Cow,
    collections::{hash_map::Entry, HashMap, HashSet},
    fmt::Display,
    str::FromStr,
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use solana_client::nonblocking::rpc_client::RpcClient;
use solana_sdk::{instruction::Instruction, pubkey::Pubkey};
use solana_system_interface::{instruction::SystemInstruction, program::ID as SYSTEM_PROGRAM_ID};

use crate::{
    config::Config,
    error::KoraError,
    sanitize_error,
    transaction::{InstructionOrigin, VersionedTransactionResolved},
};

use super::{PluginExecutionContext, TransactionPlugin};

const DEFAULT_MAX_SESSION_SLOTS: u64 = 9_000;
const DEFAULT_VERIFIER_PROGRAM: &str = "CRo58HKbghnHac1v1wdTLkC5sEYgw6mzcTF1bGfbTkc5";
const DEFAULT_REGISTRY_PROGRAM: &str = "89fZb7X3Aeh6Wrafw21iPsUCxvrfcTz5yK3Qu4gwSZe8";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StarkraftConfig {
    pub max_session_slots: u64,
    pub allow_buffered: bool,
    pub verifier_program: String,
    pub registry_program: String,
}

impl Default for StarkraftConfig {
    fn default() -> Self {
        Self {
            max_session_slots: DEFAULT_MAX_SESSION_SLOTS,
            allow_buffered: false,
            verifier_program: DEFAULT_VERIFIER_PROGRAM.to_string(),
            registry_program: DEFAULT_REGISTRY_PROGRAM.to_string(),
        }
    }
}

fn settings(config: &Config) -> Cow<'_, StarkraftConfig> {
    match &config.kora.plugins.starkraft {
        Some(settings) => Cow::Borrowed(settings),
        None => Cow::Owned(StarkraftConfig::default()),
    }
}

const INITIALIZE: u8 = 0;
const WRITE: u8 = 1;
const VERIFY: u8 = 2;
const FINALIZE: u8 = 3;
const CONSUME: u8 = 4;
const CLOSE: u8 = 5;
const VERIFY_BUFFERED: u8 = 6;
const INITIALIZE_BUFFERED: u8 = 7;
const REGISTER: u8 = 0;

const INITIALIZE_DATA_LEN: usize = 1 + 2 + 8 + 64 + 32 + 32;
const INITIALIZE_BUFFERED_PREFIX_LEN: usize = 1 + 2 + 8 + 64 + 32 + 4 + 4;
const CHUNK_HASH_LEN: usize = 32;
const EXPIRATION_SLOT: std::ops::Range<usize> = 3..11;

struct StarkraftPrograms {
    verifier: Pubkey,
    registry: Pubkey,
}

impl StarkraftPrograms {
    fn parse(settings: &StarkraftConfig) -> Result<Self, KoraError> {
        let parse = |program: &str| {
            Pubkey::from_str(program).map_err(|e| {
                KoraError::InternalServerError(format!(
                    "Invalid public key `{program}` in config: {e}"
                ))
            })
        };
        Ok(Self {
            verifier: parse(&settings.verifier_program)?,
            registry: parse(&settings.registry_program)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    CreateSession { session: Pubkey, payer: Pubkey, lamports: u64, space: u64 },
    Initialize { session: Pubkey, authority: Pubkey, expiration_slot: u64, buffered: bool },
    Close { recipient: Pubkey },
    Consume { session: Pubkey },
    Register { session: Pubkey },
    BufferedOnly,
    Unconstrained,
}

impl Step {
    fn parse(instruction: &Instruction, programs: &StarkraftPrograms) -> Option<Self> {
        let account = |index: usize| instruction.accounts.get(index).map(|meta| meta.pubkey);
        let data = instruction.data.as_slice();
        match instruction.program_id {
            solana_compute_budget_interface::ID => Some(Self::Unconstrained),
            SYSTEM_PROGRAM_ID => match bincode::deserialize(data).ok()? {
                SystemInstruction::CreateAccount { lamports, space, owner }
                    if owner == programs.verifier =>
                {
                    Some(Self::CreateSession {
                        session: account(1)?,
                        payer: account(0)?,
                        lamports,
                        space,
                    })
                }
                _ => None,
            },
            program if program == programs.verifier => match *data.first()? {
                INITIALIZE if data.len() == INITIALIZE_DATA_LEN => {
                    Self::initialize(instruction, false)
                }
                INITIALIZE_BUFFERED
                    if data.len() >= INITIALIZE_BUFFERED_PREFIX_LEN
                        && (data.len() - INITIALIZE_BUFFERED_PREFIX_LEN)
                            .is_multiple_of(CHUNK_HASH_LEN) =>
                {
                    Self::initialize(instruction, true)
                }
                CLOSE => Some(Self::Close { recipient: account(1)? }),
                WRITE | VERIFY_BUFFERED => Some(Self::BufferedOnly),
                CONSUME => Some(Self::Consume { session: account(0)? }),
                VERIFY | FINALIZE => Some(Self::Unconstrained),
                _ => None,
            },
            program if program == programs.registry => match *data.first()? {
                REGISTER => Some(Self::Register { session: account(1)? }),
                _ => None,
            },
            _ => None,
        }
    }

    fn initialize(instruction: &Instruction, buffered: bool) -> Option<Self> {
        let [session, authority, ..] = instruction.accounts.as_slice() else {
            return None;
        };
        Some(Self::Initialize {
            session: session.pubkey,
            authority: authority.pubkey,
            expiration_slot: u64::from_le_bytes(
                instruction.data.get(EXPIRATION_SLOT)?.try_into().ok()?,
            ),
            buffered,
        })
    }
}

struct ClusterState {
    max_expiration_slot: Option<u64>,
    rent_by_space: HashMap<u64, u64>,
}

impl ClusterState {
    async fn fetch(
        steps: &[Step],
        fee_payer: &Pubkey,
        settings: &StarkraftConfig,
        rpc_client: &RpcClient,
    ) -> Result<Self, KoraError> {
        let mut rent_by_space = HashMap::new();
        for step in steps {
            let Step::CreateSession { payer, space, .. } = step else {
                continue;
            };
            if payer == fee_payer {
                if let Entry::Vacant(entry) = rent_by_space.entry(*space) {
                    entry.insert(Self::rent(rpc_client, *space).await?);
                }
            }
        }

        let max_expiration_slot = if steps
            .iter()
            .any(|step| matches!(step, Step::Initialize { .. }))
        {
            Some(Self::current_slot(rpc_client).await?.saturating_add(settings.max_session_slots))
        } else {
            None
        };

        Ok(Self { max_expiration_slot, rent_by_space })
    }

    async fn rent(rpc_client: &RpcClient, space: u64) -> Result<u64, KoraError> {
        rpc_client.get_minimum_balance_for_rent_exemption(space as usize).await.map_err(|e| {
            KoraError::RpcError(format!(
                "Plugin starkraft failed to get the rent for {space} bytes: {}",
                sanitize_error!(e)
            ))
        })
    }

    async fn current_slot(rpc_client: &RpcClient) -> Result<u64, KoraError> {
        rpc_client.get_slot().await.map_err(|e| {
            KoraError::RpcError(format!(
                "Plugin starkraft failed to get the current slot: {}",
                sanitize_error!(e)
            ))
        })
    }
}

fn reject(index: usize, reason: impl Display) -> KoraError {
    KoraError::InvalidTransaction(format!("Plugin starkraft rejects instruction {index}: {reason}"))
}

pub(super) struct StarkraftPlugin;

impl StarkraftPlugin {
    fn parse_steps(
        transaction: &VersionedTransactionResolved,
        programs: &StarkraftPrograms,
    ) -> Result<Vec<Step>, KoraError> {
        transaction
            .instructions_with_origins()
            .filter(|(_, origin)| **origin == InstructionOrigin::TopLevel)
            .enumerate()
            .map(|(index, (instruction, _))| {
                Step::parse(instruction, programs).ok_or_else(|| {
                    reject(
                        index,
                        format!(
                            "this {} instruction is not part of the Starkraft session flow",
                            instruction.program_id
                        ),
                    )
                })
            })
            .collect()
    }

    fn judge_steps(
        steps: &[Step],
        fee_payer: &Pubkey,
        settings: &StarkraftConfig,
    ) -> Result<(), KoraError> {
        let initialized: HashSet<Pubkey> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Initialize { session, .. } => Some(*session),
                _ => None,
            })
            .collect();
        let registered: HashSet<Pubkey> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Register { session } => Some(*session),
                _ => None,
            })
            .collect();

        for (index, step) in steps.iter().enumerate() {
            match *step {
                Step::CreateSession { session, .. } if !initialized.contains(&session) => {
                    return Err(reject(
                        index,
                        format!(
                            "verifier account {session} is created without an Initialize in \
                             the same transaction"
                        ),
                    ));
                }
                Step::Initialize { authority, .. } if authority != *fee_payer => {
                    return Err(reject(
                        index,
                        format!(
                            "session authority {authority} is not the fee payer, so the session \
                             rent would refund to it"
                        ),
                    ));
                }
                Step::Initialize { buffered: true, .. } | Step::BufferedOnly
                    if !settings.allow_buffered =>
                {
                    return Err(reject(index, "buffered sessions need allow_buffered = true"));
                }
                Step::Consume { session } if !registered.contains(&session) => {
                    return Err(reject(
                        index,
                        format!(
                            "Consume of session {session} without a Register of it in the same \
                             transaction"
                        ),
                    ));
                }
                Step::Close { recipient } if recipient != *fee_payer => {
                    return Err(reject(
                        index,
                        format!("Close recipient {recipient} is not the fee payer"),
                    ));
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn judge_against_cluster(
        steps: &[Step],
        fee_payer: &Pubkey,
        settings: &StarkraftConfig,
        cluster: &ClusterState,
    ) -> Result<(), KoraError> {
        for (index, step) in steps.iter().enumerate() {
            match *step {
                Step::CreateSession { payer, lamports, space, .. }
                    if payer == *fee_payer
                        && cluster
                            .rent_by_space
                            .get(&space)
                            .is_none_or(|rent| lamports > *rent) =>
                {
                    return Err(reject(
                        index,
                        format!(
                            "session funded with {lamports} lamports, more than the rent-exempt \
                             minimum for {space} bytes"
                        ),
                    ));
                }
                Step::Initialize { expiration_slot, .. }
                    if cluster.max_expiration_slot.is_none_or(|max| expiration_slot > max) =>
                {
                    return Err(reject(
                        index,
                        format!(
                            "session expires at slot {expiration_slot}, more than \
                             max_session_slots ({}) after the current slot",
                            settings.max_session_slots
                        ),
                    ));
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn judge_inner_instructions(
        transaction: &VersionedTransactionResolved,
        programs: &StarkraftPrograms,
    ) -> Result<(), KoraError> {
        let all_instructions = transaction.all_instructions();
        for (instruction, origin) in transaction.instructions_with_origins() {
            let InstructionOrigin::Inner { parent_index, caller_index } = origin else {
                continue;
            };
            let caller = caller_index.map(|caller| all_instructions[caller].program_id);
            if instruction.program_id != SYSTEM_PROGRAM_ID || caller != Some(programs.registry) {
                let caller = caller.map_or("an unknown caller".to_string(), |c| c.to_string());
                return Err(reject(
                    *parent_index,
                    format!(
                        "CPI into {} from {caller}; only System CPIs from the registry are allowed",
                        instruction.program_id
                    ),
                ));
            }
        }

        Ok(())
    }
}

#[async_trait]
impl TransactionPlugin for StarkraftPlugin {
    async fn validate(
        &self,
        transaction: &VersionedTransactionResolved,
        config: &Config,
        rpc_client: &RpcClient,
        fee_payer: &Pubkey,
        _context: PluginExecutionContext,
    ) -> Result<(), KoraError> {
        let settings = &*settings(config);
        let programs = StarkraftPrograms::parse(settings)?;
        let steps = Self::parse_steps(transaction, &programs)?;
        Self::judge_inner_instructions(transaction, &programs)?;

        Self::judge_steps(&steps, fee_payer, settings)?;

        let cluster = ClusterState::fetch(&steps, fee_payer, settings, rpc_client).await?;
        Self::judge_against_cluster(&steps, fee_payer, settings, &cluster)
    }

    fn validate_config(&self, config: &Config) -> (Vec<String>, Vec<String>) {
        let settings = &*settings(config);
        let mut errors = Vec::new();
        for (name, program) in
            [("verifier", &settings.verifier_program), ("registry", &settings.registry_program)]
        {
            if Pubkey::from_str(program).is_err() {
                errors.push(format!(
                    "Invalid base58 pubkey format in [kora.plugins.starkraft] {name}_program: \
                     '{program}'"
                ));
            } else if !config.validation.allowed_programs.contains(program) {
                errors.push(format!(
                    "Starkraft plugin requires the Starkraft {name} ({program}) in allowed_programs"
                ));
            }
        }
        if let Ok(programs) = StarkraftPrograms::parse(settings) {
            if programs.verifier == programs.registry {
                errors.push(format!(
                    "Starkraft plugin needs distinct verifier and registry programs, both are {}",
                    programs.verifier
                ));
            }
        }

        let mut warnings = Vec::new();
        let usage_limit = &config.kora.usage_limit;
        if !usage_limit.enabled || usage_limit.rules.is_empty() {
            warnings.push(
                "Starkraft plugin without [kora.usage_limit] rules lets one client lock fee payer \
                 SOL in any number of sessions and registry entries"
                    .to_string(),
            );
        }

        let system = &config.validation.fee_payer_policy.system;
        if !system.allow_create_account {
            warnings.push(
                "Starkraft plugin: [validation.fee_payer_policy.system] allow_create_account=false, \
                 so the fee payer cannot fund a session account"
                    .to_string(),
            );
        }
        if !system.allow_transfer {
            warnings.push(
                "Starkraft plugin: [validation.fee_payer_policy.system] allow_transfer=false, so \
                 Register cannot pay the registry entry rent from the fee payer"
                    .to_string(),
            );
        }
        if config.validation.max_priority_fee_lamports.is_none() {
            warnings.push(
                "Starkraft plugin needs max_allowed_lamports above the session rent, and with \
                 [validation] max_priority_fee_lamports unset a sponsored transaction may spend \
                 up to that much on priority fees"
                    .to_string(),
            );
        }
        if config.validation.is_payment_required() {
            warnings.push(
                "Starkraft plugin admits only Starkraft, System CreateAccount and ComputeBudget \
                 instructions, so the payment a non-free [validation.price] model requires is rejected"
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
        config::{PluginsConfig, ProgramsConfig, TransactionPluginType},
        fee::price::{PriceConfig, PriceModel},
        tests::{common::RpcMockBuilder, config_mock::ConfigMockBuilder},
        transaction::TransactionUtil,
        usage_limit::UsageLimitRuleConfig,
    };
    use solana_client::rpc_request::RpcRequest;
    use solana_compute_budget_interface::ComputeBudgetInstruction;
    use solana_message::{Message, VersionedMessage};
    use solana_sdk::instruction::AccountMeta;
    use solana_system_interface::instruction::{allocate, assign, create_account, transfer};

    const STREAMING_SESSION_LEN: usize = 19_052;
    const VERIFIER_PROGRAM_ID: Pubkey = Pubkey::from_str_const(DEFAULT_VERIFIER_PROGRAM);
    const REGISTRY_PROGRAM_ID: Pubkey = Pubkey::from_str_const(DEFAULT_REGISTRY_PROGRAM);
    const CURRENT_SLOT: u64 = 1_000;
    const DEVNET_SESSION_RENT: u64 = 49_388_500;
    const DEVNET_ENTRY_RENT: u64 = 638_600;

    struct Fixture {
        config: Config,
        fee_payer: Pubkey,
        cluster_reachable: bool,
    }

    impl Fixture {
        fn new() -> Self {
            let mut config = ConfigMockBuilder::new()
                .with_allowed_programs(vec![
                    SYSTEM_PROGRAM_ID.to_string(),
                    solana_compute_budget_interface::ID.to_string(),
                    VERIFIER_PROGRAM_ID.to_string(),
                    REGISTRY_PROGRAM_ID.to_string(),
                ])
                .build();
            config.kora.plugins.enabled = vec![TransactionPluginType::Starkraft];
            Self { config, fee_payer: Pubkey::new_unique(), cluster_reachable: true }
        }

        fn with_buffered(mut self) -> Self {
            self.config.kora.plugins.starkraft.get_or_insert_default().allow_buffered = true;
            self
        }

        async fn validate(&self, top_level: &[Instruction]) -> Result<(), KoraError> {
            self.validate_with_inner(top_level, &[]).await
        }

        async fn validate_with_inner(
            &self,
            top_level: &[Instruction],
            inner: &[(usize, Option<usize>, Instruction)],
        ) -> Result<(), KoraError> {
            let message = VersionedMessage::Legacy(Message::new(top_level, Some(&self.fee_payer)));
            self.validate_message(message, inner).await
        }

        async fn validate_message(
            &self,
            message: VersionedMessage,
            inner: &[(usize, Option<usize>, Instruction)],
        ) -> Result<(), KoraError> {
            let mut transaction =
                TransactionUtil::new_unsigned_versioned_transaction_resolved(message).unwrap();
            for (parent_index, caller_index, instruction) in inner {
                transaction
                    .push_inner_instruction(*parent_index, *caller_index, instruction.clone())
                    .unwrap();
            }
            let (slot, rent) = if self.cluster_reachable {
                (serde_json::json!(CURRENT_SLOT), serde_json::json!(DEVNET_SESSION_RENT))
            } else {
                (serde_json::json!("unreachable"), serde_json::json!("unreachable"))
            };
            let rpc_client = RpcMockBuilder::new()
                .with_custom_mock(RpcRequest::GetSlot, slot)
                .with_custom_mock(RpcRequest::GetMinimumBalanceForRentExemption, rent)
                .build();
            TransactionPluginRunner::from_config(&self.config)
                .run(
                    &transaction,
                    &self.config,
                    &rpc_client,
                    &self.fee_payer,
                    PluginExecutionContext::SignAndSendTransaction,
                )
                .await
        }

        fn create_session(&self, session: &Pubkey) -> Instruction {
            create_session_funded_by(&self.fee_payer, session, &VERIFIER_PROGRAM_ID)
        }

        fn streaming_session(&self, session: &Pubkey, expiration_slot: u64) -> Vec<Instruction> {
            vec![
                ComputeBudgetInstruction::set_compute_unit_limit(600_000),
                self.create_session(session),
                initialize(session, &self.fee_payer, expiration_slot),
                verifier(VERIFY, vec![AccountMeta::new(*session, false)], vec![0; 39 + 64]),
            ]
        }
    }

    fn create_session_funded_by(payer: &Pubkey, session: &Pubkey, owner: &Pubkey) -> Instruction {
        create_session_with_lamports(payer, session, owner, DEVNET_SESSION_RENT)
    }

    fn create_session_with_lamports(
        payer: &Pubkey,
        session: &Pubkey,
        owner: &Pubkey,
        lamports: u64,
    ) -> Instruction {
        create_account(payer, session, lamports, STREAMING_SESSION_LEN as u64, owner)
    }

    fn verifier(tag: u8, accounts: Vec<AccountMeta>, rest: Vec<u8>) -> Instruction {
        let mut data = vec![tag];
        data.extend(rest);
        Instruction { program_id: VERIFIER_PROGRAM_ID, accounts, data }
    }

    fn initialize_args(expiration_slot: u64) -> Vec<u8> {
        let mut data = 33u16.to_le_bytes().to_vec();
        data.extend(expiration_slot.to_le_bytes());
        data.extend([7; 64]);
        data.extend([8; 32]);
        data
    }

    fn session_accounts(session: &Pubkey, authority: &Pubkey) -> Vec<AccountMeta> {
        vec![AccountMeta::new(*session, true), AccountMeta::new_readonly(*authority, false)]
    }

    fn initialize(session: &Pubkey, authority: &Pubkey, expiration_slot: u64) -> Instruction {
        let mut rest = initialize_args(expiration_slot);
        rest.extend([9; 32]);
        verifier(INITIALIZE, session_accounts(session, authority), rest)
    }

    fn initialize_buffered(
        session: &Pubkey,
        authority: &Pubkey,
        expiration_slot: u64,
    ) -> Instruction {
        let mut rest = initialize_args(expiration_slot);
        rest.extend(512u32.to_le_bytes());
        rest.extend(1_024u32.to_le_bytes());
        rest.extend([1; 2 * 32]);
        verifier(INITIALIZE_BUFFERED, session_accounts(session, authority), rest)
    }

    fn close(session: &Pubkey, recipient: &Pubkey) -> Instruction {
        verifier(
            CLOSE,
            vec![AccountMeta::new(*session, false), AccountMeta::new(*recipient, false)],
            vec![],
        )
    }

    fn consume(session: &Pubkey, authority: &Pubkey) -> Instruction {
        verifier(
            CONSUME,
            vec![AccountMeta::new(*session, false), AccountMeta::new_readonly(*authority, true)],
            vec![8; 32],
        )
    }

    fn register(entry: &Pubkey, session: &Pubkey, payer: &Pubkey) -> Instruction {
        let mut data = vec![REGISTER];
        data.extend(1u16.to_le_bytes());
        data.extend([5; 32]);
        Instruction {
            program_id: REGISTRY_PROGRAM_ID,
            accounts: vec![
                AccountMeta::new(*entry, false),
                AccountMeta::new_readonly(*session, false),
                AccountMeta::new(*payer, true),
                AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
            ],
            data,
        }
    }

    fn assert_rejects(result: Result<(), KoraError>, expected: &str) {
        let message = result.expect_err("plugin starkraft should reject").to_string();
        assert!(
            message.contains("Plugin starkraft rejects instruction") && message.contains(expected),
            "unexpected error: {message}"
        );
    }

    #[tokio::test]
    async fn accepts_streaming_session_creation() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();

        fixture
            .validate(&fixture.streaming_session(&session, CURRENT_SLOT + 100))
            .await
            .expect("a streaming session refunding to the fee payer is sponsored");
    }

    #[tokio::test]
    async fn rejects_session_authority_other_than_fee_payer() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let attacker = Pubkey::new_unique();
        let mut transaction = fixture.streaming_session(&session, CURRENT_SLOT + 1);
        transaction[2] = initialize(&session, &attacker, CURRENT_SLOT + 1);

        assert_rejects(
            fixture.validate(&transaction).await,
            &format!("instruction 2: session authority {attacker} is not the fee payer"),
        );
    }

    #[tokio::test]
    async fn rejects_bad_sessions_before_querying_the_cluster() {
        let mut fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let mut transaction = fixture.streaming_session(&session, CURRENT_SLOT + 1);
        fixture.cluster_reachable = false;

        let message =
            fixture.validate(&transaction).await.expect_err("cluster is down").to_string();
        assert!(message.contains("failed to get the rent"), "{message}");

        let attacker = Pubkey::new_unique();
        transaction[2] = initialize(&session, &attacker, CURRENT_SLOT + 1);
        assert_rejects(
            fixture.validate(&transaction).await,
            &format!("session authority {attacker} is not the fee payer"),
        );
    }

    #[tokio::test]
    async fn caps_session_expiration_at_max_session_slots() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let cap = CURRENT_SLOT + settings(&fixture.config).max_session_slots;

        fixture
            .validate(&fixture.streaming_session(&session, cap))
            .await
            .expect("expiring exactly max_session_slots ahead is allowed");
        assert_rejects(
            fixture.validate(&fixture.streaming_session(&session, cap + 1)).await,
            &format!("instruction 2: session expires at slot {}", cap + 1),
        );
    }

    #[tokio::test]
    async fn rejects_verifier_account_created_without_initialize() {
        let fixture = Fixture::new();
        let created = Pubkey::new_unique();
        let initialized = Pubkey::new_unique();

        assert_rejects(
            fixture.validate(&[fixture.create_session(&created)]).await,
            &format!("instruction 0: verifier account {created} is created without an Initialize"),
        );
        assert_rejects(
            fixture
                .validate(&[
                    fixture.create_session(&created),
                    initialize(&initialized, &fixture.fee_payer, CURRENT_SLOT + 1),
                ])
                .await,
            &format!("instruction 0: verifier account {created} is created without an Initialize"),
        );
    }

    #[tokio::test]
    async fn fee_payer_funds_a_session_with_at_most_its_rent() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let with_lamports = |payer: &Pubkey, lamports: u64| {
            let mut transaction = fixture.streaming_session(&session, CURRENT_SLOT + 1);
            transaction[1] =
                create_session_with_lamports(payer, &session, &VERIFIER_PROGRAM_ID, lamports);
            transaction
        };

        assert_rejects(
            fixture.validate(&with_lamports(&fixture.fee_payer, DEVNET_SESSION_RENT + 1)).await,
            &format!(
                "instruction 1: session funded with {} lamports, more than the rent-exempt \
                 minimum for {STREAMING_SESSION_LEN} bytes",
                DEVNET_SESSION_RENT + 1
            ),
        );
        fixture
            .validate(&with_lamports(&Pubkey::new_unique(), DEVNET_SESSION_RENT + 1))
            .await
            .expect("lamports the fee payer does not fund are outside the rule");
    }

    #[tokio::test]
    async fn rejects_create_account_owned_by_another_program() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();

        for owner in [SYSTEM_PROGRAM_ID, REGISTRY_PROGRAM_ID, Pubkey::new_unique()] {
            assert_rejects(
                fixture
                    .validate(&[
                        create_session_funded_by(&fixture.fee_payer, &session, &owner),
                        initialize(&session, &fixture.fee_payer, CURRENT_SLOT + 1),
                    ])
                    .await,
                &format!("instruction 0: this {SYSTEM_PROGRAM_ID} instruction is not part"),
            );
        }
    }

    #[tokio::test]
    async fn rejects_top_level_fee_payer_transfer() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let mut transaction = fixture.streaming_session(&session, CURRENT_SLOT + 1);
        transaction.push(transfer(&fixture.fee_payer, &Pubkey::new_unique(), 1));

        assert_rejects(
            fixture.validate(&transaction).await,
            &format!("instruction 4: this {SYSTEM_PROGRAM_ID} instruction is not part"),
        );
    }

    #[tokio::test]
    async fn rejects_unknown_or_malformed_verifier_instructions() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let mut short_initialize = initialize(&session, &fixture.fee_payer, CURRENT_SLOT + 1);
        short_initialize.data.pop();
        let mut missing_authority = initialize(&session, &fixture.fee_payer, CURRENT_SLOT + 1);
        missing_authority.accounts.pop();
        let session_only = vec![AccountMeta::new(session, false)];

        for instruction in [
            verifier(8, session_only.clone(), vec![]),
            Instruction { program_id: VERIFIER_PROGRAM_ID, accounts: session_only, data: vec![] },
            short_initialize,
            missing_authority,
            verifier(CLOSE, vec![AccountMeta::new(session, false)], vec![]),
        ] {
            assert_rejects(
                fixture.validate(&[instruction]).await,
                &format!("instruction 0: this {VERIFIER_PROGRAM_ID} instruction is not part"),
            );
        }
    }

    #[tokio::test]
    async fn rejects_foreign_program_and_unknown_registry_tag() {
        let fixture = Fixture::new();
        let foreign = Pubkey::new_unique();
        let session = Pubkey::new_unique();
        let mut unknown_register = register(&Pubkey::new_unique(), &session, &fixture.fee_payer);
        unknown_register.data[0] = 1;

        assert_rejects(
            fixture
                .validate(&[Instruction { program_id: foreign, accounts: vec![], data: vec![0] }])
                .await,
            &format!("instruction 0: this {foreign} instruction is not part"),
        );
        assert_rejects(
            fixture.validate(&[unknown_register]).await,
            &format!("instruction 0: this {REGISTRY_PROGRAM_ID} instruction is not part"),
        );
    }

    #[tokio::test]
    async fn buffered_sessions_need_allow_buffered() {
        let session = Pubkey::new_unique();
        let transactions = |fee_payer: &Pubkey| {
            [
                vec![
                    create_session_funded_by(fee_payer, &session, &VERIFIER_PROGRAM_ID),
                    initialize_buffered(&session, fee_payer, CURRENT_SLOT + 1),
                ],
                vec![verifier(WRITE, vec![AccountMeta::new(session, false)], vec![0; 7 + 512])],
                vec![verifier(VERIFY_BUFFERED, vec![AccountMeta::new(session, false)], vec![])],
            ]
        };

        let fixture = Fixture::new();
        for (transaction, index) in transactions(&fixture.fee_payer).iter().zip([1, 0, 0]) {
            assert_rejects(
                fixture.validate(transaction).await,
                &format!("instruction {index}: buffered sessions need allow_buffered = true"),
            );
        }

        let fixture = Fixture::new().with_buffered();
        for transaction in transactions(&fixture.fee_payer) {
            fixture.validate(&transaction).await.expect("allow_buffered admits buffered sessions");
        }
    }

    #[tokio::test]
    async fn close_refunds_only_to_fee_payer() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let attacker = Pubkey::new_unique();

        fixture
            .validate(&[close(&session, &fixture.fee_payer)])
            .await
            .expect("closing a session to the fee payer is allowed");
        assert_rejects(
            fixture.validate(&[close(&session, &attacker)]).await,
            &format!("instruction 0: Close recipient {attacker} is not the fee payer"),
        );
    }

    #[tokio::test]
    async fn accepts_consume_register_and_close_with_registry_system_cpis() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let entry = Pubkey::new_unique();

        fixture
            .validate_with_inner(
                &[
                    ComputeBudgetInstruction::set_compute_unit_limit(100_000),
                    consume(&session, &fixture.fee_payer),
                    register(&entry, &session, &fixture.fee_payer),
                    close(&session, &fixture.fee_payer),
                ],
                &[
                    (2, Some(2), transfer(&fixture.fee_payer, &entry, DEVNET_ENTRY_RENT)),
                    (2, Some(2), allocate(&entry, 120)),
                    (2, Some(2), assign(&entry, &REGISTRY_PROGRAM_ID)),
                ],
            )
            .await
            .expect("Register may pay the entry rent from the fee payer through System");
    }

    #[tokio::test]
    async fn rejects_consume_unless_the_same_transaction_registers_the_session() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let other_session = Pubkey::new_unique();
        let entry = Pubkey::new_unique();
        let expected = format!("instruction 0: Consume of session {session} without a Register");

        assert_rejects(
            fixture
                .validate(&[
                    consume(&session, &fixture.fee_payer),
                    close(&session, &fixture.fee_payer),
                ])
                .await,
            &expected,
        );
        assert_rejects(
            fixture
                .validate(&[
                    consume(&session, &fixture.fee_payer),
                    register(&entry, &other_session, &fixture.fee_payer),
                ])
                .await,
            &expected,
        );
    }

    #[tokio::test]
    async fn rejects_inner_instructions_outside_registry_system_cpis() {
        let fixture = Fixture::new();
        let session = Pubkey::new_unique();
        let entry = Pubkey::new_unique();
        let top_level =
            [consume(&session, &fixture.fee_payer), register(&entry, &session, &fixture.fee_payer)];
        let drain = transfer(&fixture.fee_payer, &Pubkey::new_unique(), 1);

        assert_rejects(
            fixture.validate_with_inner(&top_level, &[(0, Some(0), drain.clone())]).await,
            &format!("instruction 0: CPI into {SYSTEM_PROGRAM_ID} from {VERIFIER_PROGRAM_ID}"),
        );
        assert_rejects(
            fixture.validate_with_inner(&top_level, &[(1, None, drain)]).await,
            &format!("instruction 1: CPI into {SYSTEM_PROGRAM_ID} from an unknown caller"),
        );
        assert_rejects(
            fixture
                .validate_with_inner(&top_level, &[(1, Some(1), consume(&session, &entry))])
                .await,
            &format!("instruction 1: CPI into {VERIFIER_PROGRAM_ID} from {REGISTRY_PROGRAM_ID}"),
        );
    }

    #[tokio::test]
    async fn honors_configured_program_ids() {
        let mut fixture = Fixture::new();
        let verifier = Pubkey::new_unique();
        let registry = Pubkey::new_unique();
        fixture.config.kora.plugins.starkraft.get_or_insert_default().verifier_program =
            verifier.to_string();
        fixture.config.kora.plugins.starkraft.get_or_insert_default().registry_program =
            registry.to_string();
        let session = Pubkey::new_unique();
        let entry = Pubkey::new_unique();
        let retarget = |mut instruction: Instruction| {
            instruction.program_id = match instruction.program_id {
                VERIFIER_PROGRAM_ID => verifier,
                REGISTRY_PROGRAM_ID => registry,
                program => program,
            };
            instruction
        };
        let create = |owner| create_session_funded_by(&fixture.fee_payer, &session, owner);
        let initialize = initialize(&session, &fixture.fee_payer, CURRENT_SLOT + 1);
        let register = register(&entry, &session, &fixture.fee_payer);
        let rent = [(0, Some(0), transfer(&fixture.fee_payer, &entry, DEVNET_ENTRY_RENT))];

        assert_rejects(
            fixture.validate(&[create(&VERIFIER_PROGRAM_ID), initialize.clone()]).await,
            &format!("instruction 0: this {SYSTEM_PROGRAM_ID} instruction is not part"),
        );
        assert_rejects(
            fixture.validate(&[create(&verifier), initialize.clone()]).await,
            &format!("instruction 1: this {VERIFIER_PROGRAM_ID} instruction is not part"),
        );
        fixture
            .validate(&[create(&verifier), retarget(initialize)])
            .await
            .expect("a session on the configured verifier is sponsored");

        assert_rejects(
            fixture.validate_with_inner(std::slice::from_ref(&register), &rent).await,
            &format!("instruction 0: this {REGISTRY_PROGRAM_ID} instruction is not part"),
        );
        fixture
            .validate_with_inner(&[retarget(register)], &rent)
            .await
            .expect("the configured registry may pay the entry rent through System");

        fixture.config.kora.plugins.starkraft.get_or_insert_default().registry_program =
            "not-a-pubkey".to_string();
        let message = fixture.validate(&[]).await.expect_err("fails closed").to_string();
        assert!(message.contains("Invalid public key `not-a-pubkey`"), "{message}");
    }

    fn allowlist(program: Pubkey) -> ProgramsConfig {
        ProgramsConfig::Allowlist(vec![program.to_string()])
    }

    fn sponsoring_config() -> Config {
        let mut config = ConfigMockBuilder::new()
            .with_allowed_programs(vec![
                VERIFIER_PROGRAM_ID.to_string(),
                REGISTRY_PROGRAM_ID.to_string(),
            ])
            .with_price_model(PriceModel::Free)
            .with_max_allowed_lamports(DEVNET_SESSION_RENT)
            .with_max_priority_fee_lamports(100_000)
            .with_usage_limit_enabled(true)
            .build();
        config.kora.usage_limit.rules =
            vec![UsageLimitRuleConfig::Transaction { max: 10, window_seconds: None }];
        config.validation.fee_payer_policy.system.allow_create_account = true;
        config.validation.fee_payer_policy.system.allow_transfer = true;
        config
    }

    #[test]
    fn validate_config_reports_errors_and_warnings() {
        assert_eq!(StarkraftPlugin.validate_config(&sponsoring_config()), (vec![], vec![]));

        type Breakage = fn(&mut Config);
        let cases: [(Breakage, bool, &str); 11] = [
            (
                |c| c.validation.allowed_programs = allowlist(REGISTRY_PROGRAM_ID),
                true,
                "Starkraft verifier",
            ),
            (
                |c| c.validation.allowed_programs = allowlist(VERIFIER_PROGRAM_ID),
                true,
                "Starkraft registry",
            ),
            (
                |c| {
                    c.kora.plugins.starkraft.get_or_insert_default().verifier_program =
                        Pubkey::new_unique().to_string()
                },
                true,
                "Starkraft verifier",
            ),
            (
                |c| {
                    c.kora.plugins.starkraft.get_or_insert_default().registry_program =
                        "not-a-pubkey".to_string()
                },
                true,
                "registry_program: 'not-a-pubkey'",
            ),
            (
                |c| {
                    let starkraft = c.kora.plugins.starkraft.get_or_insert_default();
                    starkraft.registry_program = starkraft.verifier_program.clone()
                },
                true,
                "distinct verifier and registry",
            ),
            (|c| c.kora.usage_limit.enabled = false, false, "[kora.usage_limit]"),
            (|c| c.kora.usage_limit.rules.clear(), false, "[kora.usage_limit]"),
            (
                |c| c.validation.fee_payer_policy.system.allow_create_account = false,
                false,
                "allow_create_account=false",
            ),
            (
                |c| c.validation.fee_payer_policy.system.allow_transfer = false,
                false,
                "allow_transfer=false",
            ),
            (
                |c| c.validation.max_priority_fee_lamports = None,
                false,
                "max_priority_fee_lamports unset",
            ),
            (|c| c.validation.price = PriceConfig::default(), false, "non-free [validation.price]"),
        ];
        for (index, (breakage, is_error, expected)) in cases.into_iter().enumerate() {
            let mut config = sponsoring_config();
            breakage(&mut config);

            let (errors, warnings) = StarkraftPlugin.validate_config(&config);

            let (hit, other) = if is_error { (&errors, &warnings) } else { (&warnings, &errors) };
            assert!(
                hit.len() == 1 && hit[0].contains(expected) && other.is_empty(),
                "case {index}: expected only {expected:?}, got {errors:?} {warnings:?}"
            );
        }
    }

    #[derive(serde::Deserialize)]
    struct ClientFixture {
        fee_payer: String,
        create_transaction: String,
        finish_transaction: String,
    }

    #[tokio::test]
    async fn accepts_transactions_built_by_the_starkraft_client() {
        let client: ClientFixture =
            serde_json::from_str(include_str!("../tests/starkraft_fixture.json")).unwrap();
        let message =
            |encoded: &str| TransactionUtil::decode_b64_transaction(encoded).unwrap().message;
        let entry_rent_transfer = |parent: usize, fee_payer: &Pubkey| {
            vec![(
                parent,
                Some(parent),
                transfer(fee_payer, &Pubkey::new_unique(), DEVNET_ENTRY_RENT),
            )]
        };

        let mut sponsor = Fixture::new();
        sponsor.fee_payer = Pubkey::from_str(&client.fee_payer).unwrap();
        sponsor.validate_message(message(&client.create_transaction), &[]).await.unwrap();
        sponsor
            .validate_message(
                message(&client.finish_transaction),
                &entry_rent_transfer(0, &sponsor.fee_payer),
            )
            .await
            .unwrap();

        let mut other = Fixture::new();
        other.fee_payer = Pubkey::new_unique();
        assert_rejects(
            other.validate_message(message(&client.create_transaction), &[]).await,
            &format!("session authority {} is not the fee payer", client.fee_payer),
        );
        assert_rejects(
            other.validate_message(message(&client.finish_transaction), &[]).await,
            &format!("Close recipient {} is not the fee payer", client.fee_payer),
        );
    }

    #[test]
    fn config_parses_with_defaults_and_rejects_unknown_fields() {
        let plugins: PluginsConfig = toml::from_str("enabled = [\"starkraft\"]\n").unwrap();
        assert_eq!(plugins.enabled, vec![TransactionPluginType::Starkraft]);
        assert!(plugins.starkraft.is_none());

        let plugins: PluginsConfig = toml::from_str("[starkraft]\n").unwrap();
        let starkraft = plugins.starkraft.expect("an empty section is still present");
        assert_eq!(starkraft.max_session_slots, 9_000);
        assert!(!starkraft.allow_buffered);
        assert_eq!(starkraft.verifier_program, VERIFIER_PROGRAM_ID.to_string());
        assert_eq!(starkraft.registry_program, REGISTRY_PROGRAM_ID.to_string());

        let verifier = Pubkey::new_unique().to_string();
        let plugins: PluginsConfig =
            toml::from_str(&format!("[starkraft]\nverifier_program = \"{verifier}\"\n")).unwrap();
        let starkraft = plugins.starkraft.unwrap();
        assert_eq!(starkraft.verifier_program, verifier);
        assert_eq!(starkraft.registry_program, REGISTRY_PROGRAM_ID.to_string());

        assert!(toml::from_str::<PluginsConfig>("[starkraft]\nmax_slots = 1\n").is_err());
    }
}
