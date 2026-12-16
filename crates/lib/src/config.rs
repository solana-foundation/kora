use http::HeaderValue;
use serde::{Deserialize, Deserializer, Serialize};
use solana_sdk::pubkey::Pubkey;
use solana_transaction::versioned::TransactionVersion;
use spl_token_2022_interface::extension::ExtensionType;
use std::{env, fs, path::Path, str::FromStr};
use toml;
use url::Url;

use crate::{
    bundle::JitoConfig,
    constant::{
        DEFAULT_CACHE_ACCOUNT_TTL, DEFAULT_CACHE_DEFAULT_TTL, DEFAULT_CACHE_PRICE_TTL,
        DEFAULT_FEE_PAYER_BALANCE_METRICS_EXPIRY_SECONDS, DEFAULT_MAX_REQUEST_BODY_SIZE,
        DEFAULT_MAX_TIMESTAMP_AGE, DEFAULT_METRICS_ENDPOINT, DEFAULT_METRICS_PORT,
        DEFAULT_METRICS_SCRAPE_INTERVAL, DEFAULT_PROTECTED_METHODS,
        DEFAULT_RECAPTCHA_SCORE_THRESHOLD,
    },
    error::KoraError,
    fee::price::{PriceConfig, PriceModel},
    oracle::PriceSource,
    sanitize_error,
    token::spl_token_2022_util::{
        get_all_account_extension_names, get_all_mint_extension_names,
        parse_account_extension_string, parse_mint_extension_string,
    },
};

pub use crate::usage_limit::{UsageLimitConfig, UsageLimitRuleConfig};

pub const CORS_WILDCARD: &str = "*";

/// Validates a CORS origin `scheme://host[:port]` without path, query, fragment, or trailing slash.
pub fn is_valid_cors_origin(origin: &str) -> bool {
    if origin == CORS_WILDCARD {
        return true;
    }

    let url = match Url::parse(origin) {
        Ok(u) => u,
        Err(_) => return false,
    };

    if url.scheme() != "http" && url.scheme() != "https" {
        return false;
    }

    if url.path() != "" && url.path() != "/" {
        return false;
    }

    if url.query().is_some() || url.fragment().is_some() {
        return false;
    }

    if !url.username().is_empty() || url.password().is_some() {
        return false;
    }

    // A valid origin per Fetch spec exactly matches its ascii_serialization.
    origin == url.origin().ascii_serialization()
}

pub enum CorsOriginsClassification {
    Empty,
    AllInvalid,
    Wildcard { has_redundant: bool },
    ValidWithSomeInvalid { valid_origins: Vec<HeaderValue>, invalid_origins: Vec<String> },
    AllValid { valid_origins: Vec<HeaderValue> },
}

pub fn classify_cors_origins(origins: &[String]) -> CorsOriginsClassification {
    if origins.is_empty() {
        return CorsOriginsClassification::Empty;
    }

    if origins.iter().any(|o| o == CORS_WILDCARD) {
        return CorsOriginsClassification::Wildcard { has_redundant: origins.len() > 1 };
    }

    let mut valid_origins = Vec::new();
    let mut invalid_origins = Vec::new();

    for o in origins {
        if is_valid_cors_origin(o) {
            if let Ok(hv) = o.parse::<HeaderValue>() {
                valid_origins.push(hv);
                continue;
            }
        }
        invalid_origins.push(o.clone());
    }

    if valid_origins.is_empty() {
        CorsOriginsClassification::AllInvalid
    } else if !invalid_origins.is_empty() {
        CorsOriginsClassification::ValidWithSomeInvalid { valid_origins, invalid_origins }
    } else {
        CorsOriginsClassification::AllValid { valid_origins }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub validation: ValidationConfig,
    pub kora: KoraConfig,
    #[serde(default)]
    pub metrics: MetricsConfig,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MetricsConfig {
    pub enabled: bool,
    pub endpoint: String,
    pub port: u16,
    /// Unused. Accepted so configs that still set it keep loading.
    pub scrape_interval: u64,
    pub fee_payer_balance: FeePayerBalanceMetricsConfig,
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            endpoint: DEFAULT_METRICS_ENDPOINT.to_string(),
            port: DEFAULT_METRICS_PORT,
            scrape_interval: DEFAULT_METRICS_SCRAPE_INTERVAL,
            fee_payer_balance: FeePayerBalanceMetricsConfig::default(),
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeePayerBalanceMetricsConfig {
    pub enabled: bool,
    pub expiry_seconds: u64,
}

impl Default for FeePayerBalanceMetricsConfig {
    fn default() -> Self {
        Self { enabled: false, expiry_seconds: DEFAULT_FEE_PAYER_BALANCE_METRICS_EXPIRY_SECONDS }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SplTokenConfig {
    All,
    #[serde(untagged)]
    Allowlist(Vec<String>),
}

impl Default for SplTokenConfig {
    fn default() -> Self {
        SplTokenConfig::Allowlist(vec![])
    }
}

impl<'a> IntoIterator for &'a SplTokenConfig {
    type Item = &'a String;
    type IntoIter = std::slice::Iter<'a, String>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            SplTokenConfig::All => [].iter(),
            SplTokenConfig::Allowlist(tokens) => tokens.iter(),
        }
    }
}

impl SplTokenConfig {
    pub fn has_token(&self, token: &str) -> bool {
        match self {
            SplTokenConfig::All => true,
            SplTokenConfig::Allowlist(tokens) => tokens.iter().any(|s| s == token),
        }
    }

    pub fn has_tokens(&self) -> bool {
        match self {
            SplTokenConfig::All => true,
            SplTokenConfig::Allowlist(tokens) => !tokens.is_empty(),
        }
    }

    pub fn as_slice(&self) -> &[String] {
        match self {
            SplTokenConfig::All => &[],
            SplTokenConfig::Allowlist(v) => v.as_slice(),
        }
    }

    pub fn iter(&self) -> std::slice::Iter<'_, String> {
        self.into_iter()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ProgramsConfig {
    All,
    #[serde(untagged)]
    Allowlist(Vec<String>),
}

impl<'a> IntoIterator for &'a ProgramsConfig {
    type Item = &'a String;
    type IntoIter = std::slice::Iter<'a, String>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            ProgramsConfig::All => [].iter(),
            ProgramsConfig::Allowlist(programs) => programs.iter(),
        }
    }
}

impl Default for ProgramsConfig {
    fn default() -> Self {
        ProgramsConfig::Allowlist(Vec::new())
    }
}

impl ProgramsConfig {
    pub fn is_all(&self) -> bool {
        matches!(self, ProgramsConfig::All)
    }

    pub fn contains(&self, program: &str) -> bool {
        match self {
            ProgramsConfig::All => true,
            ProgramsConfig::Allowlist(programs) => programs.iter().any(|p| p == program),
        }
    }

    pub fn as_slice(&self) -> &[String] {
        match self {
            ProgramsConfig::All => &[],
            ProgramsConfig::Allowlist(v) => v.as_slice(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValidationConfig {
    pub max_allowed_lamports: u64,
    /// Maximum priority fee in lamports a transaction may request.
    /// Unset = unlimited, 0 = not allowed.
    #[serde(default)]
    pub max_priority_fee_lamports: Option<u64>,
    pub max_signatures: u64,
    pub allowed_programs: ProgramsConfig,
    /// Programs that may run in a sponsored transaction as long as no instruction for them,
    /// top-level or CPI, includes the fee payer. Transfers made inside them never count as
    /// payment. Default: empty. No effect when `allowed_programs = "All"`.
    #[serde(default)]
    pub sponsor_only_programs: ProgramsConfig,
    /// Token mints the node supports. Token transfers, burns, approvals and account handoffs
    /// out of the fee payer are only allowed for these mints; tokens the client owns are not
    /// filtered.
    pub allowed_tokens: Vec<String>,
    pub allowed_spl_paid_tokens: SplTokenConfig,
    pub disallowed_accounts: Vec<String>,
    pub price_source: PriceSource,
    #[serde(default)] // Default for backward compatibility
    pub fee_payer_policy: FeePayerPolicy,
    #[serde(default)]
    pub price: PriceConfig,
    #[serde(default, alias = "token2022")]
    pub token_2022: Token2022Config,
    /// Allow durable transactions (nonce-based). Default: false.
    /// When false, rejects any transaction containing AdvanceNonceAccount instruction.
    /// WARNING: Enabling with dynamic pricing creates price arbitrage risk.
    #[serde(default)]
    pub allow_durable_transactions: bool,
    /// Transaction message versions accepted: any of "legacy", 0, 1.
    /// Default: all versions.
    #[serde(default = "default_allowed_transaction_versions")]
    pub allowed_transaction_versions: Vec<TransactionVersion>,
    /// Maximum allowed age of oracle price data in slots. 0 = disabled (default).
    /// When >0, prices with a block_id older than `current_slot - max_price_staleness_slots` are rejected.
    #[serde(default)]
    pub max_price_staleness_slots: u64,
    /// Programs where at least one must be called by the transaction (OR semantics).
    /// Each required program must also be listed in `allowed_programs` or `sponsor_only_programs`.
    /// Default: empty (no restriction).
    #[serde(default)]
    pub require_one_of_programs: Vec<String>,
    /// When true, checks configured mint addresses against other known clusters
    /// and warns if a mint is found on a different cluster than the one connected.
    /// Disabled by default: the check contacts public RPC endpoints, which may be undesirable
    /// for operators who want to keep their mint addresses private.
    #[serde(default)]
    pub cross_cluster_check: bool,
    #[serde(default = "default_cross_cluster_endpoints", skip_serializing)]
    pub cross_cluster_endpoints: Vec<String>,
    /// HTTP price API used when `price_source = "Custom"`. Not serialized: the URL may carry
    /// an API key.
    #[serde(default, skip_serializing)]
    pub custom_price_source: Option<CustomPriceSourceConfig>,
}

/// A USD price API, used when `price_source = "Custom"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct CustomPriceSourceConfig {
    /// Request URL with `{mints}` (one request, comma-separated mints) or `{mint}` (one
    /// request per mint).
    pub url: String,
    /// RFC 6901 JSON pointer to the USD price, with `{mint}` for the mint, e.g. `/{mint}/usd`.
    pub price_pointer: String,
    /// Header that carries the API key. Set together with `api_key_env`.
    #[serde(default)]
    pub api_key_header: Option<String>,
    /// Name of the environment variable that holds the API key.
    #[serde(default)]
    pub api_key_env: Option<String>,
}

pub(crate) fn default_allowed_transaction_versions() -> Vec<TransactionVersion> {
    vec![TransactionVersion::LEGACY, TransactionVersion::Number(0), TransactionVersion::Number(1)]
}

fn default_cross_cluster_endpoints() -> Vec<String> {
    vec![
        "https://api.mainnet-beta.solana.com".to_string(),
        "https://api.devnet.solana.com".to_string(),
        "https://api.testnet.solana.com".to_string(),
    ]
}

impl ValidationConfig {
    pub fn is_payment_required(&self) -> bool {
        !matches!(&self.price.model, PriceModel::Free)
    }

    pub fn supports_token(&self, token: &str) -> bool {
        self.allowed_spl_paid_tokens.has_token(token)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct FeePayerPolicy {
    pub system: SystemInstructionPolicy,
    pub spl_token: SplTokenInstructionPolicy,
    pub token_2022: Token2022InstructionPolicy,
    pub alt: AltInstructionPolicy,
    pub bpf_loader_upgradeable: BpfLoaderUpgradeableInstructionPolicy,
    pub loader_v4: LoaderV4InstructionPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SystemInstructionPolicy {
    /// Allow fee payer to be the sender in System Transfer/TransferWithSeed instructions
    pub allow_transfer: bool,
    /// Allow fee payer to be the authority in System Assign/AssignWithSeed instructions. The fee
    /// payer account itself can never be reassigned to a program other than the System program.
    pub allow_assign: bool,
    /// Allow fee payer to be the funder or the seeded base signer in System
    /// CreateAccount/CreateAccountWithSeed/CreateAccountAllowPrefund instructions. The fee payer
    /// can never be the account being created.
    pub allow_create_account: bool,
    /// Allow fee payer to be the account in System Allocate, or the seeded base signer in
    /// AllocateWithSeed instructions
    pub allow_allocate: bool,
    /// Nested policy for nonce account operations
    pub nonce: NonceInstructionPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct NonceInstructionPolicy {
    /// Allow fee payer to be set as the nonce authority in InitializeNonceAccount instructions
    pub allow_initialize: bool,
    /// Allow fee payer to be the nonce authority in AdvanceNonceAccount instructions
    pub allow_advance: bool,
    /// Allow fee payer to be the nonce authority or the nonce account in WithdrawNonceAccount
    /// instructions
    pub allow_withdraw: bool,
    /// Allow fee payer to be the current nonce authority in AuthorizeNonceAccount instructions
    pub allow_authorize: bool,
    // Note: UpgradeNonceAccount not included - has no authority parameter, cannot validate fee payer involvement
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct SplTokenInstructionPolicy {
    /// Allow fee payer to be the owner in SPL Token Transfer/TransferChecked instructions
    pub allow_transfer: bool,
    /// Allow fee payer to be the owner in SPL Token Burn/BurnChecked instructions. Burned tokens are
    /// priced and counted against `max_allowed_lamports`, so the mint needs a price.
    pub allow_burn: bool,
    /// Allow fee payer to be the close authority in SPL Token CloseAccount instructions. A token
    /// account the fee payer owns, or one missing before the transaction, is always rejected.
    pub allow_close_account: bool,
    /// Allow fee payer to be the owner in SPL Token Approve/ApproveChecked instructions. The approved
    /// amount is priced and counted against `max_allowed_lamports`, so the mint needs a price.
    pub allow_approve: bool,
    /// Allow fee payer to be the owner in SPL Token Revoke instructions
    pub allow_revoke: bool,
    /// Allow fee payer to be the current or the new authority in SPL Token SetAuthority instructions
    /// When the fee payer hands a token account's owner or close authority to someone else, the
    /// account's lamports and token balance count against max_allowed_lamports.
    pub allow_set_authority: bool,
    /// Allow fee payer to be the mint authority in SPL Token MintTo/MintToChecked instructions
    pub allow_mint_to: bool,
    /// Allow fee payer to be the mint or freeze authority in SPL Token InitializeMint/InitializeMint2 instructions
    pub allow_initialize_mint: bool,
    /// Allow fee payer to be set as the owner in SPL Token InitializeAccount instructions
    pub allow_initialize_account: bool,
    /// Allow fee payer to be a signer in SPL Token InitializeMultisig instructions
    pub allow_initialize_multisig: bool,
    /// Allow fee payer to be the freeze authority in SPL Token FreezeAccount instructions
    pub allow_freeze_account: bool,
    /// Allow fee payer to be the freeze authority in SPL Token ThawAccount instructions
    pub allow_thaw_account: bool,
    /// Allow fee payer to be the authority in SPL Token WithdrawExcessLamports instructions
    pub allow_withdraw_excess_lamports: bool,
    /// Allow fee payer to be the authority in SPL Token UnwrapLamports instructions
    pub allow_unwrap_lamports: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Token2022InstructionPolicy {
    /// Allow fee payer to be the owner in Token2022 Transfer/TransferChecked instructions
    pub allow_transfer: bool,
    /// Allow fee payer to be the owner in Token2022 Burn/BurnChecked instructions. Burned tokens are
    /// priced and counted against `max_allowed_lamports`, so the mint needs a price.
    pub allow_burn: bool,
    /// Allow fee payer to be the close authority in Token2022 CloseAccount instructions. A token
    /// account the fee payer owns, or one missing before the transaction, is always rejected.
    pub allow_close_account: bool,
    /// Allow fee payer to be the owner in Token2022 Approve/ApproveChecked instructions. The approved
    /// amount is priced and counted against `max_allowed_lamports`, so the mint needs a price.
    pub allow_approve: bool,
    /// Allow fee payer to be the owner in Token2022 Revoke instructions
    pub allow_revoke: bool,
    /// Allow fee payer to be the current or the new authority in Token2022 SetAuthority instructions
    /// When the fee payer hands a token account's owner or close authority to someone else, the
    /// account's lamports and token balance count against max_allowed_lamports.
    pub allow_set_authority: bool,
    /// Allow fee payer to be the mint authority in Token2022 MintTo/MintToChecked instructions
    pub allow_mint_to: bool,
    /// Allow fee payer to be the mint or freeze authority in Token2022 InitializeMint/InitializeMint2 instructions
    pub allow_initialize_mint: bool,
    /// Allow fee payer to be set as the owner in Token2022 InitializeAccount instructions
    pub allow_initialize_account: bool,
    /// Allow fee payer to be a signer in Token2022 InitializeMultisig instructions
    pub allow_initialize_multisig: bool,
    /// Allow fee payer to be planted as a future Token2022 extension authority/delegate during
    /// extension initialization.
    pub allow_initialize_extension_authority: bool,
    /// Allow fee payer to be used as the current authority for Token2022 extension update/admin
    /// instructions.
    pub allow_update_extension_authority: bool,
    /// Allow fee payer to be the mint authority that signs Token2022 TokenMetadata Initialize,
    /// TokenGroup InitializeGroup and TokenGroup InitializeMember instructions, or the group
    /// update authority in InitializeMember. The caller chooses the resulting update authority
    /// or group.
    pub allow_initialize_interface_extension: bool,
    /// Allow fee payer to be the withdraw-withheld authority in Token2022
    /// WithdrawWithheldTokensFromMint/WithdrawWithheldTokensFromAccounts instructions. The
    /// withdrawn fees go to a destination the caller chooses.
    pub allow_withdraw_withheld_tokens: bool,
    /// Allow fee payer to be the freeze authority in Token2022 FreezeAccount instructions
    pub allow_freeze_account: bool,
    /// Allow fee payer to be the freeze authority in Token2022 ThawAccount instructions
    pub allow_thaw_account: bool,
    /// Allow fee payer to be the authority in Token2022 WithdrawExcessLamports instructions
    #[serde(default)]
    pub allow_withdraw_excess_lamports: bool,
    /// Allow fee payer to be the authority in Token2022 UnwrapLamports instructions
    #[serde(default)]
    pub allow_unwrap_lamports: bool,
    /// Allow fee payer to be the payer, the owner, or a multisig signer in Token2022 Reallocate
    /// instructions. As payer, the rent for the grown account is a System Transfer CPI from the
    /// fee payer, so funding it also requires system.allow_transfer.
    #[serde(default)]
    pub allow_reallocate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct AltInstructionPolicy {
    /// Allow fee payer to be authority/payer in ALT CreateLookupTable instructions
    pub allow_create: bool,
    /// Allow fee payer to be authority/payer in ALT ExtendLookupTable instructions
    pub allow_extend: bool,
    /// Allow fee payer to be authority in ALT FreezeLookupTable instructions
    pub allow_freeze: bool,
    /// Allow fee payer to be authority in ALT DeactivateLookupTable instructions
    pub allow_deactivate: bool,
    /// Allow fee payer to be authority in ALT CloseLookupTable instructions. The recipient must
    /// always be the fee payer, regardless of this flag.
    pub allow_close: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct BpfLoaderUpgradeableInstructionPolicy {
    /// Allow fee payer to be the buffer authority in InitializeBuffer instructions
    pub allow_initialize_buffer: bool,
    /// Allow fee payer to be the buffer authority in Write instructions
    pub allow_write: bool,
    /// Allow fee payer to be the payer or upgrade authority in DeployWithMaxDataLen
    pub allow_deploy_with_max_data_len: bool,
    /// Allow fee payer to be the upgrade authority in Upgrade instructions
    pub allow_upgrade: bool,
    /// Allow fee payer to be the current or the new authority in SetAuthority (drainage vector
    /// — hands program control to a new authority that can then close + drain)
    pub allow_set_authority: bool,
    /// Allow fee payer to be the current or the new authority in SetAuthorityChecked
    pub allow_set_authority_checked: bool,
    /// Allow fee payer to be the authority in Close instructions. The recipient slot is not
    /// flag-gated: an unconditional drainage guard rejects a fee-payer authority paired with a
    /// foreign recipient
    pub allow_close: bool,
    /// Allow fee payer to be the payer in ExtendProgram instructions
    pub allow_extend_program: bool,
    /// Allow fee payer to be the authority or payer in ExtendProgramChecked
    /// (variant of ExtendProgram that also requires the authority's signature)
    pub allow_extend_program_checked: bool,
    /// Allow fee payer to be the current authority in Migrate instructions
    /// (moves the program to loader-v4)
    pub allow_migrate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct LoaderV4InstructionPolicy {
    /// Allow fee payer to be the authority in Write instructions
    pub allow_write: bool,
    /// Allow fee payer to be the authority in Copy instructions
    pub allow_copy: bool,
    /// Allow fee payer to be the authority or the recipient in SetProgramLength instructions. An
    /// unconditional drainage guard additionally requires the recipient to be the fee payer
    /// whenever the fee payer is the authority
    pub allow_set_program_length: bool,
    /// Allow fee payer to be the authority in Deploy instructions
    pub allow_deploy: bool,
    /// Allow fee payer to be the authority in Retract instructions
    pub allow_retract: bool,
    /// Allow fee payer to be the current or the new authority in TransferAuthority instructions
    pub allow_transfer_authority: bool,
    /// Allow fee payer to be the current authority in Finalize instructions
    pub allow_finalize: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Token2022Config {
    pub blocked_mint_extensions: Vec<String>,
    pub blocked_account_extensions: Vec<String>,
    #[serde(default)]
    pub transfer_hook_policy: TransferHookPolicy,
    #[serde(default)]
    pub allow_confidential_transfers: bool,
    #[serde(default)]
    pub allow_token_metadata_instructions: bool,
    #[serde(default)]
    pub allow_token_group_instructions: bool,
    #[serde(skip)]
    parsed_blocked_mint_extensions: Option<Vec<ExtensionType>>,
    #[serde(skip)]
    parsed_blocked_account_extensions: Option<Vec<ExtensionType>>,
}

/// Which signing flows accept a mutable TransferHook authority on mints listed in
/// `allowed_tokens`. Transfers of any other mint with a mutable authority are rejected under
/// every policy.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum TransferHookPolicy {
    /// Reject mutable TransferHook authority on all signing flows.
    #[default]
    DenyAll,
    /// Reject mutable TransferHook authority on delayed-signing flows
    /// (signTransaction/signBundle). On immediate sign-and-send flows, allow it only for
    /// `allowed_tokens` mints.
    DenyMutableForDelayedSigning,
    /// Allow mutable TransferHook authority for `allowed_tokens` mints on all flows.
    AllowAll,
}

impl Token2022Config {
    /// Must be called after deserialization to populate the cached extension fields.
    pub fn initialize(&mut self) -> Result<(), String> {
        let mut mint_extensions = Vec::new();
        for name in &self.blocked_mint_extensions {
            match parse_mint_extension_string(name) {
                Some(ext) => {
                    mint_extensions.push(ext);
                }
                None => {
                    return Err(format!(
                        "Invalid mint extension name: '{}'. Valid names are: {:?}",
                        name,
                        get_all_mint_extension_names()
                    ));
                }
            }
        }
        self.parsed_blocked_mint_extensions = Some(mint_extensions);

        let mut account_extensions = Vec::new();
        for name in &self.blocked_account_extensions {
            match parse_account_extension_string(name) {
                Some(ext) => {
                    account_extensions.push(ext);
                }
                None => {
                    return Err(format!(
                        "Invalid account extension name: '{}'. Valid names are: {:?}",
                        name,
                        get_all_account_extension_names()
                    ));
                }
            }
        }
        self.parsed_blocked_account_extensions = Some(account_extensions);

        Ok(())
    }

    pub fn get_blocked_mint_extensions(&self) -> &[ExtensionType] {
        self.parsed_blocked_mint_extensions.as_deref().unwrap_or(&[])
    }

    pub fn get_blocked_account_extensions(&self) -> &[ExtensionType] {
        self.parsed_blocked_account_extensions.as_deref().unwrap_or(&[])
    }

    pub fn is_mint_extension_blocked(&self, ext: ExtensionType) -> bool {
        match &self.parsed_blocked_mint_extensions {
            Some(exts) => exts.contains(&ext),
            None => self
                .blocked_mint_extensions
                .iter()
                .any(|name| parse_mint_extension_string(name) == Some(ext)),
        }
    }

    pub fn is_account_extension_blocked(&self, ext: ExtensionType) -> bool {
        match &self.parsed_blocked_account_extensions {
            Some(exts) => exts.contains(&ext),
            None => self
                .blocked_account_extensions
                .iter()
                .any(|name| parse_account_extension_string(name) == Some(ext)),
        }
    }
}

fn deserialize_removed_method<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    bool::deserialize(deserializer)?;
    Ok(false)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct EnabledMethods {
    pub liveness: bool,
    pub estimate_transaction_fee: bool,
    pub get_supported_tokens: bool,
    pub get_payer_signer: bool,
    pub sign_transaction: bool,
    pub sign_and_send_transaction: bool,
    /// The method was removed. The key is still accepted so configs that set it keep loading,
    /// but it always reads as `false` so `getConfig` never advertises it.
    #[serde(deserialize_with = "deserialize_removed_method")]
    pub transfer_transaction: bool,
    pub get_blockhash: bool,
    pub get_config: bool,
    pub get_version: bool,
    /// Bundle methods (require bundle.enabled = true)
    pub estimate_bundle_fee: bool,
    pub sign_and_send_bundle: bool,
    pub sign_bundle: bool,
}

impl EnabledMethods {
    pub fn iter(&self) -> impl Iterator<Item = bool> {
        self.into_iter()
    }

    pub fn get_enabled_method_names(&self) -> Vec<String> {
        [
            (self.liveness, "liveness"),
            (self.estimate_transaction_fee, "estimateTransactionFee"),
            (self.estimate_bundle_fee, "estimateBundleFee"),
            (self.get_supported_tokens, "getSupportedTokens"),
            (self.get_payer_signer, "getPayerSigner"),
            (self.sign_transaction, "signTransaction"),
            (self.sign_and_send_transaction, "signAndSendTransaction"),
            (self.get_blockhash, "getBlockhash"),
            (self.get_config, "getConfig"),
            (self.get_version, "getVersion"),
            (self.sign_and_send_bundle, "signAndSendBundle"),
            (self.sign_bundle, "signBundle"),
        ]
        .into_iter()
        .filter(|(enabled, _)| *enabled)
        .map(|(_, name)| name.to_string())
        .collect()
    }
}

impl IntoIterator for &EnabledMethods {
    type Item = bool;
    type IntoIter = std::array::IntoIter<bool, 12>;

    fn into_iter(self) -> Self::IntoIter {
        [
            self.liveness,
            self.estimate_transaction_fee,
            self.get_supported_tokens,
            self.get_payer_signer,
            self.sign_transaction,
            self.sign_and_send_transaction,
            self.get_blockhash,
            self.get_config,
            self.get_version,
            self.estimate_bundle_fee,
            self.sign_and_send_bundle,
            self.sign_bundle,
        ]
        .into_iter()
    }
}

impl Default for EnabledMethods {
    fn default() -> Self {
        Self {
            liveness: true,
            estimate_transaction_fee: true,
            get_supported_tokens: true,
            get_payer_signer: true,
            sign_transaction: true,
            sign_and_send_transaction: true,
            transfer_transaction: false,
            get_blockhash: true,
            get_config: true,
            get_version: true,
            // Bundle methods default to false (opt-in)
            estimate_bundle_fee: false,
            sign_and_send_bundle: false,
            sign_bundle: false,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheConfig {
    /// Redis URL for caching (e.g., "redis://localhost:6379")
    pub url: Option<String>,
    /// Enable caching for RPC calls
    pub enabled: bool,
    /// Default TTL for cached entries in seconds
    pub default_ttl: u64,
    /// TTL for account data cache in seconds
    pub account_ttl: u64,
    /// TTL for token price data cache in seconds
    #[serde(default)]
    pub price_ttl: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            url: None,
            enabled: false,
            default_ttl: DEFAULT_CACHE_DEFAULT_TTL,
            account_ttl: DEFAULT_CACHE_ACCOUNT_TTL,
            price_ttl: DEFAULT_CACHE_PRICE_TTL,
        }
    }
}

impl CacheConfig {
    /// Resolve the Redis URL to use. Priority: `KORA_REDIS_URL` env var over the `url`
    /// field from the TOML config. Returns `None` when neither is set.
    pub fn resolved_url(&self) -> Option<String> {
        std::env::var("KORA_REDIS_URL").ok().or_else(|| self.url.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum TransactionPluginType {
    GasSwap,
    DeployAuthority,
    CreateAccountOnlyVia,
    Starkraft,
    PqKeyRegistry,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct PluginsConfig {
    /// List of enabled transaction plugins, executed for sign/signAndSend flows
    pub enabled: Vec<TransactionPluginType>,
    /// Settings for the `create_account_only_via` plugin
    pub create_account_only_via: CreateAccountOnlyViaConfig,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starkraft: Option<crate::plugin::StarkraftConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pq_key_registry: Option<crate::plugin::PqKeyRegistryConfig>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct CreateAccountOnlyViaConfig {
    /// Programs whose CPIs are the only place the fee payer may fund account creation
    pub programs: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KoraConfig {
    pub rate_limit: u64,
    /// Optional global pre-auth rate limit that explicitly rejects requests with HTTP 429 when exceeded
    pub global_rate_limit: Option<u64>,
    pub cors_allow_origins: Vec<String>,
    pub max_request_body_size: usize,
    pub enabled_methods: EnabledMethods,
    pub auth: AuthConfig,
    /// Optional payment address to receive payments (defaults to signer address)
    pub payment_address: Option<String>,
    pub cache: CacheConfig,
    pub usage_limit: UsageLimitConfig,
    /// Transaction plugins executed during sign/signAndSend flows
    pub plugins: PluginsConfig,
    /// Bundle support configuration
    pub bundle: BundleConfig,
    /// Lighthouse configuration for fee payer balance protection
    pub lighthouse: LighthouseConfig,
    /// When true, forces signature verification on all requests regardless of client's sig_verify parameter.
    /// Prevents TOCTOU attacks where simulation passes but on-chain execution differs.
    pub force_sig_verify: bool,
    /// Timeout for signing a transaction in seconds. Default: 10.
    pub sign_timeout_seconds: u64,
    /// Maximum number of retries for signing a transaction. Default: 2.
    pub sign_max_retries: u32,
    /// Solana RPC failover tuning. Endpoints come from `--rpc-url`, never from this file.
    pub rpc_failover: RpcFailoverConfig,
}

impl Default for KoraConfig {
    fn default() -> Self {
        Self {
            rate_limit: 100,
            global_rate_limit: None,
            cors_allow_origins: vec![CORS_WILDCARD.to_string()],
            max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE,
            enabled_methods: EnabledMethods::default(),
            auth: AuthConfig::default(),
            payment_address: None,
            cache: CacheConfig::default(),
            usage_limit: UsageLimitConfig::default(),
            plugins: PluginsConfig::default(),
            bundle: BundleConfig::default(),
            lighthouse: LighthouseConfig::default(),
            force_sig_verify: false,
            sign_timeout_seconds: 10,
            sign_max_retries: 2,
            rpc_failover: RpcFailoverConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RpcFailoverConfig {
    /// Timeout for one attempt against one endpoint, in seconds. Default: 10.
    pub attempt_timeout_seconds: u64,
    /// Overall timeout for one RPC call across all endpoints, in seconds. Default: 90.
    pub request_timeout_seconds: u64,
    /// Consecutive endpoint failures that open its circuit breaker. Default: 3.
    pub failure_threshold: u32,
    /// Wait before an open breaker lets one probe request through, in seconds. Default: 30.
    pub cooldown_seconds: u64,
}

impl Default for RpcFailoverConfig {
    fn default() -> Self {
        Self {
            attempt_timeout_seconds: 10,
            request_timeout_seconds: 90,
            failure_threshold: 3,
            cooldown_seconds: 30,
        }
    }
}

/// Configuration for bundle support (wraps provider-specific configs)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BundleConfig {
    /// Enable bundle support
    pub enabled: bool,
    /// Jito-specific configuration
    pub jito: JitoConfig,
}

/// Configuration for Lighthouse assertions to protect fee payer balance
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LighthouseConfig {
    /// Enable Lighthouse assertions for fee payer protection
    pub enabled: bool,
    /// If true, fail when adding assertion would exceed transaction size limit.
    /// If false, skip adding the assertion silently.
    pub fail_if_transaction_size_overflow: bool,
}

impl Default for LighthouseConfig {
    fn default() -> Self {
        Self { enabled: false, fail_if_transaction_size_overflow: true }
    }
}

fn deserialize_api_keys<'de, D>(deserializer: D) -> Result<Option<Vec<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum ApiKeys {
        String(String),
        Vec(Vec<String>),
    }

    let keys = match Option::<ApiKeys>::deserialize(deserializer)? {
        Some(ApiKeys::String(key)) => vec![key],
        Some(ApiKeys::Vec(keys)) => keys,
        None => vec![],
    };
    let keys: Vec<String> = keys
        .iter()
        .map(|key| key.trim())
        .filter(|key| !key.is_empty())
        .map(str::to_string)
        .collect();
    Ok((!keys.is_empty()).then_some(keys))
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthConfig {
    #[serde(alias = "api_key", deserialize_with = "deserialize_api_keys")]
    pub api_keys: Option<Vec<String>>,
    pub hmac_secret: Option<String>,
    pub recaptcha_secret: Option<String>,
    pub recaptcha_score_threshold: f64,
    pub max_timestamp_age: i64,
    pub protected_methods: Vec<String>,
}

impl Default for AuthConfig {
    fn default() -> Self {
        Self {
            api_keys: None,
            hmac_secret: None,
            recaptcha_secret: None,
            recaptcha_score_threshold: DEFAULT_RECAPTCHA_SCORE_THRESHOLD,
            max_timestamp_age: DEFAULT_MAX_TIMESTAMP_AGE,
            protected_methods: DEFAULT_PROTECTED_METHODS.iter().map(|s| s.to_string()).collect(),
        }
    }
}

impl AuthConfig {
    pub(crate) const API_KEY_ENV: &'static str = "KORA_API_KEY";
    pub(crate) const HMAC_SECRET_ENV: &'static str = "KORA_HMAC_SECRET";
    pub(crate) const RECAPTCHA_SECRET_ENV: &'static str = "KORA_RECAPTCHA_SECRET";

    pub(crate) fn normalize_optional_secret(value: Option<String>) -> Option<String> {
        value.filter(|value| !value.is_empty())
    }

    /// Resolve a secret env-first: a non-empty environment variable overrides the config value.
    /// This is the same precedence the running server applies, so validation and runtime agree.
    pub(crate) fn resolve_secret(env_var: &str, config_value: Option<&str>) -> Option<String> {
        Self::normalize_optional_secret(std::env::var(env_var).ok())
            .or_else(|| Self::normalize_optional_secret(config_value.map(str::to_string)))
    }

    pub(crate) fn resolved_api_keys(&self) -> Option<Vec<String>> {
        if let Some(env_key) = Self::normalize_optional_secret(env::var(Self::API_KEY_ENV).ok()) {
            Some(vec![env_key])
        } else {
            self.api_keys.clone()
        }
    }

    pub(crate) fn resolved_hmac_secret(&self) -> Option<String> {
        Self::resolve_secret(Self::HMAC_SECRET_ENV, self.hmac_secret.as_deref())
    }

    pub(crate) fn resolved_recaptcha_secret(&self) -> Option<String> {
        Self::resolve_secret(Self::RECAPTCHA_SECRET_ENV, self.recaptcha_secret.as_deref())
    }

    /// Whether API-key or HMAC auth is in effect after env-first resolution (what the server enforces).
    pub(crate) fn has_resolved_auth(&self) -> bool {
        self.resolved_api_keys().is_some() || self.resolved_hmac_secret().is_some()
    }

    /// Auth fields where a non-empty environment variable overrides a *different* non-empty
    /// kora.toml value. Returns fully-formed warning messages.
    pub(crate) fn env_overridden_fields(&self) -> Vec<String> {
        let mut warnings = Vec::new();

        let standard_warning = |env_var: &str, field: &str| {
            format!(
                "⚠️  SECURITY: environment variable {} overrides {}. The environment \
                 value takes precedence at runtime; if you rotated the secret in kora.toml, the \
                 stale environment value is still in effect. Unset {} or align it with the config.",
                env_var, field, env_var
            )
        };

        if let Some(env_val) = Self::normalize_optional_secret(env::var(Self::API_KEY_ENV).ok()) {
            if let Some(cfg_keys) = &self.api_keys {
                if cfg_keys.len() > 1 {
                    warnings.push(format!(
                        "⚠️  SECURITY: environment variable {} overrides ALL {} configured keys \
                         in [kora.auth].api_keys. The environment value takes precedence at runtime. \
                         Unset {} to use the multiple configured keys.",
                        Self::API_KEY_ENV,
                        cfg_keys.len(),
                        Self::API_KEY_ENV
                    ));
                } else if cfg_keys.len() == 1 && cfg_keys[0] != env_val {
                    warnings.push(standard_warning(Self::API_KEY_ENV, "[kora.auth].api_keys"));
                }
            }
        }

        for (env_var, label, config_value) in [
            (Self::HMAC_SECRET_ENV, "[kora.auth].hmac_secret", self.hmac_secret.as_deref()),
            (
                Self::RECAPTCHA_SECRET_ENV,
                "[kora.auth].recaptcha_secret",
                self.recaptcha_secret.as_deref(),
            ),
        ] {
            let env_value = Self::normalize_optional_secret(std::env::var(env_var).ok());
            let config_value = Self::normalize_optional_secret(config_value.map(str::to_string));
            if matches!((env_value, config_value), (Some(env), Some(cfg)) if env != cfg) {
                warnings.push(standard_warning(env_var, label));
            }
        }

        warnings
    }
}

impl Config {
    pub fn load_config<P: AsRef<Path>>(path: P) -> Result<Config, KoraError> {
        let contents = fs::read_to_string(path).map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to read config file: {}",
                sanitize_error!(e)
            ))
        })?;

        let mut config: Config = toml::from_str(&contents).map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to parse config file: {}",
                sanitize_error!(e)
            ))
        })?;

        config.validation.token_2022.initialize().map_err(|e| {
            KoraError::InternalServerError(format!(
                "Failed to initialize Token2022 config: {}",
                sanitize_error!(e)
            ))
        })?;

        Ok(config)
    }
}

impl KoraConfig {
    /// Get the payment address from config or fallback to signer address
    pub fn get_payment_address(&self, signer_pubkey: &Pubkey) -> Result<Pubkey, KoraError> {
        if let Some(payment_address_str) = &self.payment_address {
            let payment_address = Pubkey::from_str(payment_address_str).map_err(|_| {
                KoraError::InternalServerError("Invalid payment_address format".to_string())
            })?;
            Ok(payment_address)
        } else {
            Ok(*signer_pubkey)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        fee::price::PriceModel,
        tests::toml_mock::{create_invalid_config, ConfigBuilder},
    };

    use super::*;

    #[test]
    fn test_example_configs_ship_no_auth_secrets() {
        let examples = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples");
        let mut pending = vec![examples];
        let mut checked = 0;
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|name| name != "node_modules") {
                        pending.push(path);
                    }
                } else if path.file_name().is_some_and(|name| name == "kora.toml") {
                    let config = Config::load_config(&path).unwrap();
                    assert!(config.kora.auth.api_keys.is_none(), "{}", path.display());
                    assert!(config.kora.auth.hmac_secret.is_none(), "{}", path.display());
                    checked += 1;
                }
            }
        }
        assert!(checked > 0);
    }

    #[test]
    fn test_is_valid_cors_origin_table() {
        let cases = vec![
            (CORS_WILDCARD, true),
            // Valid IPv4/Hostnames
            ("https://example.com", true),
            ("http://example.com", true),
            ("https://example.com:8080", true),
            ("https://localhost", true),
            ("https://127.0.0.1", true),
            // Valid IPv6
            ("https://[::1]", true),
            ("https://[::1]:8080", true),
            ("https://[2001:db8::1]", true),
            // Malformed/Empty hosts
            ("https://", false),
            ("https://:8080", false),
            ("https://[]:8080", false),
            ("https://example.com:", false),
            // Invalid IPv6 brackets
            ("https://[not-ipv6]", false),
            ("https://[::1]garbage", false),
            ("https://[::1]garbage:8080", false),
            // Invalid ports
            ("https://example.com:badport", false),
            ("https://example.com:99999", false),
            // Userinfo/Credentials
            ("https://user@example.com", false),
            ("https://user:pass@example.com", false),
            // Paths, Queries, Fragments
            ("https://example.com/", false),
            ("https://example.com/path", false),
            ("https://example.com?q=1", false),
            ("https://example.com#frag", false),
            // Other invalid schemes
            ("ftp://example.com", false),
            ("ws://example.com", false),
            ("example.com", false),
        ];

        for (input, expected) in cases {
            assert_eq!(is_valid_cors_origin(input), expected, "Failed on input: '{}'", input);
        }
    }

    #[test]
    fn test_load_valid_config() {
        let config = ConfigBuilder::new()
            .with_programs(vec!["program1", "program2"])
            .with_tokens(vec!["token1", "token2"])
            .with_spl_paid_tokens(SplTokenConfig::Allowlist(vec!["token3".to_string()]))
            .with_disallowed_accounts(vec!["account1"])
            .build_config()
            .unwrap();

        assert_eq!(config.validation.max_allowed_lamports, 1000000000);
        assert_eq!(config.validation.max_signatures, 10);
        assert_eq!(
            config.validation.allowed_programs,
            ProgramsConfig::Allowlist(vec!["program1".to_string(), "program2".to_string()])
        );
        assert_eq!(config.validation.allowed_tokens, vec!["token1", "token2"]);
        assert_eq!(
            config.validation.allowed_spl_paid_tokens,
            SplTokenConfig::Allowlist(vec!["token3".to_string()])
        );
        assert_eq!(config.validation.disallowed_accounts, vec!["account1"]);
        assert_eq!(config.validation.price_source, PriceSource::Jupiter);
        assert_eq!(config.kora.rate_limit, 100);
        assert!(config.kora.enabled_methods.estimate_transaction_fee);
        assert!(config.kora.enabled_methods.sign_and_send_transaction);
    }

    #[test]
    fn test_removed_transfer_transaction_never_reads_as_enabled() {
        let config = ConfigBuilder::new()
            .with_enabled_methods(&[("transfer_transaction", true)])
            .build_config()
            .unwrap();

        assert!(!config.kora.enabled_methods.transfer_transaction);
        assert!(!config
            .kora
            .enabled_methods
            .get_enabled_method_names()
            .contains(&"transferTransaction".to_string()));
    }

    #[test]
    fn test_load_config_with_enabled_methods() {
        let config = ConfigBuilder::new()
            .with_programs(vec!["program1", "program2"])
            .with_tokens(vec!["token1", "token2"])
            .with_spl_paid_tokens(SplTokenConfig::Allowlist(vec!["token3".to_string()]))
            .with_disallowed_accounts(vec!["account1"])
            .with_enabled_methods(&[
                ("liveness", true),
                ("estimate_transaction_fee", false),
                ("get_supported_tokens", true),
                ("sign_transaction", true),
                ("sign_and_send_transaction", false),
                ("get_blockhash", true),
                ("get_config", true),
                ("get_payer_signer", true),
                ("get_version", true),
            ])
            .build_config()
            .unwrap();

        assert_eq!(config.kora.rate_limit, 100);
        assert!(config.kora.enabled_methods.liveness);
        assert!(!config.kora.enabled_methods.estimate_transaction_fee);
        assert!(config.kora.enabled_methods.get_supported_tokens);
        assert!(config.kora.enabled_methods.sign_transaction);
        assert!(!config.kora.enabled_methods.sign_and_send_transaction);
        assert!(config.kora.enabled_methods.get_blockhash);
        assert!(config.kora.enabled_methods.get_config);
    }

    #[test]
    fn test_load_invalid_config() {
        let result = create_invalid_config("invalid toml content");
        assert!(result.is_err());
    }

    #[test]
    fn test_load_nonexistent_file() {
        let result = Config::load_config("nonexistent_file.toml");
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_spl_payment_config() {
        let config =
            ConfigBuilder::new().with_spl_paid_tokens(SplTokenConfig::All).build_config().unwrap();

        assert_eq!(config.validation.allowed_spl_paid_tokens, SplTokenConfig::All);
    }

    #[test]
    fn test_parse_allowed_programs_all_from_toml() {
        let toml_content = r#"
                            [validation]
                            max_allowed_lamports = 1
                            max_signatures = 1
                            allowed_programs = "All"
                            allowed_tokens = []
                            allowed_spl_paid_tokens = []
                            disallowed_accounts = []
                            price_source = "Mock"

                            [kora]
                            rate_limit = 1
                            "#;
        let config = crate::tests::toml_mock::create_invalid_config(toml_content)
            .expect("TOML with allowed_programs = \"All\" should parse");
        assert_eq!(config.validation.allowed_programs, ProgramsConfig::All);
    }

    fn validation_toml_with(extra: &str) -> String {
        format!(
            r#"
            [validation]
            max_allowed_lamports = 1
            max_signatures = 1
            allowed_programs = []
            allowed_tokens = []
            allowed_spl_paid_tokens = []
            disallowed_accounts = []
            price_source = "Mock"
            {extra}

            [kora]
            rate_limit = 1
            "#
        )
    }

    #[test]
    fn test_parse_custom_price_source_table() {
        let config = crate::tests::toml_mock::create_invalid_config(&validation_toml_with(
            r#"
            [validation.custom_price_source]
            url = "https://prices.example.com/v1?ids={mints}"
            price_pointer = "/{mint}/usd"
            api_key_header = "x-api-key"
            api_key_env = "PRICE_API_KEY"
            "#,
        ))
        .expect("TOML with [validation.custom_price_source] should parse");

        assert_eq!(
            config.validation.custom_price_source,
            Some(CustomPriceSourceConfig {
                url: "https://prices.example.com/v1?ids={mints}".to_string(),
                price_pointer: "/{mint}/usd".to_string(),
                api_key_header: Some("x-api-key".to_string()),
                api_key_env: Some("PRICE_API_KEY".to_string()),
            })
        );
        assert!(crate::tests::toml_mock::create_invalid_config(&validation_toml_with(""))
            .unwrap()
            .validation
            .custom_price_source
            .is_none());
    }

    #[test]
    fn test_sponsor_only_programs_defaults_to_empty_and_parses_all() {
        let config = crate::tests::toml_mock::create_invalid_config(&validation_toml_with(""))
            .expect("TOML without sponsor_only_programs should parse");
        assert_eq!(config.validation.sponsor_only_programs, ProgramsConfig::Allowlist(vec![]));

        let config = crate::tests::toml_mock::create_invalid_config(&validation_toml_with(
            r#"sponsor_only_programs = "All""#,
        ))
        .expect("TOML with sponsor_only_programs = \"All\" should parse");
        assert_eq!(config.validation.sponsor_only_programs, ProgramsConfig::All);
    }

    #[test]
    fn test_allowed_transaction_versions_defaults_to_all() {
        let config = crate::tests::toml_mock::create_invalid_config(&validation_toml_with(""))
            .expect("TOML without allowed_transaction_versions should parse");
        assert_eq!(
            config.validation.allowed_transaction_versions,
            vec![
                TransactionVersion::LEGACY,
                TransactionVersion::Number(0),
                TransactionVersion::Number(1)
            ]
        );
    }

    #[test]
    fn test_allowed_transaction_versions_parses_mixed_array() {
        let config = crate::tests::toml_mock::create_invalid_config(&validation_toml_with(
            r#"allowed_transaction_versions = ["legacy", 1]"#,
        ))
        .expect("TOML with a mixed allowed_transaction_versions array should parse");
        assert_eq!(
            config.validation.allowed_transaction_versions,
            vec![TransactionVersion::LEGACY, TransactionVersion::Number(1)]
        );
    }

    #[test]
    fn test_allowed_transaction_versions_rejects_non_version_values() {
        for value in [r#"["0"]"#, r#"["v0"]"#, r#"["Legacy"]"#, "[256]", "[-1]"] {
            let result = crate::tests::toml_mock::create_invalid_config(&validation_toml_with(
                &format!("allowed_transaction_versions = {value}"),
            ));
            assert!(result.is_err(), "allowed_transaction_versions = {value} should not parse");
        }
    }

    #[test]
    fn test_transaction_version_json_serialization() {
        let json = serde_json::to_string(&default_allowed_transaction_versions()).unwrap();
        assert_eq!(json, r#"["legacy",0,1]"#);
    }

    #[test]
    fn test_allowed_programs_json_serialization() {
        // ProgramsConfig::All must serialize as the string "All" — the user-facing
        // getConfig contract depends on this wire format.
        let all_json = serde_json::to_string(&ProgramsConfig::All).unwrap();
        assert_eq!(all_json, "\"All\"");

        let allowlist_json = serde_json::to_string(&ProgramsConfig::Allowlist(vec![
            "program1".to_string(),
            "program2".to_string(),
        ]))
        .unwrap();
        assert_eq!(allowlist_json, "[\"program1\",\"program2\"]");
    }

    #[test]
    fn test_parse_margin_price_config() {
        let config = ConfigBuilder::new().with_margin_price(0.1).build_config().unwrap();

        match &config.validation.price.model {
            PriceModel::Margin { margin } => {
                assert_eq!(*margin, 0.1);
            }
            _ => panic!("Expected Margin price model"),
        }
    }

    #[test]
    fn test_parse_fixed_price_config() {
        let config = ConfigBuilder::new()
            .with_fixed_price(1000000, "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU")
            .build_config()
            .unwrap();

        match &config.validation.price.model {
            PriceModel::Fixed { amount, token, strict } => {
                assert_eq!(*amount, 1000000);
                assert_eq!(token, "4zMMC9srt5Ri5X14GAgXhaHii3GnPAEERYPJgZJDncDU");
                assert!(!strict);
            }
            _ => panic!("Expected Fixed price model"),
        }
    }

    #[test]
    fn test_parse_free_price_config() {
        let config = ConfigBuilder::new().with_free_price().build_config().unwrap();

        match &config.validation.price.model {
            PriceModel::Free => {}
            _ => panic!("Expected Free price model"),
        }
    }

    #[test]
    fn test_parse_missing_price_config() {
        let config = ConfigBuilder::new().build_config().unwrap();

        match &config.validation.price.model {
            PriceModel::Margin { margin } => {
                assert_eq!(*margin, 0.0);
            }
            _ => panic!("Expected default Margin price model with 0.0 margin"),
        }
    }

    #[test]
    fn test_parse_invalid_price_config() {
        let result = ConfigBuilder::new().with_invalid_price("invalid_type").build_config();

        assert!(result.is_err());
        if let Err(KoraError::InternalServerError(msg)) = result {
            assert!(msg.contains("Failed to parse config file"));
        } else {
            panic!("Expected InternalServerError with parsing failure message");
        }
    }

    #[test]
    fn test_token2022_config_parsing() {
        let config = ConfigBuilder::new()
            .with_token2022_extensions(
                vec!["transfer_fee_config", "pausable"],
                vec!["memo_transfer", "cpi_guard"],
            )
            .build_config()
            .unwrap();

        assert_eq!(
            config.validation.token_2022.blocked_mint_extensions,
            vec!["transfer_fee_config", "pausable"]
        );
        assert_eq!(
            config.validation.token_2022.blocked_account_extensions,
            vec!["memo_transfer", "cpi_guard"]
        );

        let mint_extensions = config.validation.token_2022.get_blocked_mint_extensions();
        assert_eq!(mint_extensions.len(), 2);

        let account_extensions = config.validation.token_2022.get_blocked_account_extensions();
        assert_eq!(account_extensions.len(), 2);
    }

    #[test]
    fn test_token2022_config_invalid_extension() {
        let result = ConfigBuilder::new()
            .with_token2022_extensions(vec!["invalid_extension"], vec![])
            .build_config();

        assert!(result.is_err());
        if let Err(KoraError::InternalServerError(msg)) = result {
            assert!(msg.contains("Failed to initialize Token2022 config"));
            assert!(msg.contains("Invalid mint extension name: 'invalid_extension'"));
        } else {
            panic!("Expected InternalServerError with Token2022 initialization failure");
        }
    }

    #[test]
    fn test_token2022_config_default() {
        let config = ConfigBuilder::new().build_config().unwrap();

        assert!(config.validation.token_2022.blocked_mint_extensions.is_empty());
        assert!(config.validation.token_2022.blocked_account_extensions.is_empty());
        assert_eq!(config.validation.token_2022.transfer_hook_policy, TransferHookPolicy::DenyAll);

        assert!(config.validation.token_2022.get_blocked_mint_extensions().is_empty());
        assert!(config.validation.token_2022.get_blocked_account_extensions().is_empty());
    }

    #[test]
    fn test_token2022_transfer_hook_policy_parsing() {
        let config = ConfigBuilder::new()
            .with_custom_section(
                r#"[validation.token_2022]
transfer_hook_policy = "allow_all"
"#,
            )
            .build_config()
            .unwrap();

        assert_eq!(config.validation.token_2022.transfer_hook_policy, TransferHookPolicy::AllowAll);
    }

    #[test]
    fn test_token2022_config_parsing_alias_token2022_table() {
        let wrong_key_alias_toml = r#"
[validation]
max_allowed_lamports = 1
max_signatures = 1
allowed_programs = []
allowed_tokens = []
allowed_spl_paid_tokens = []
disallowed_accounts = []
price_source = "Mock"

[validation.token2022]
blocked_mint_extensions = ["interest_bearing_config"]
blocked_account_extensions = ["memo_transfer"]

[kora]
rate_limit = 1
"#;

        let config = crate::tests::toml_mock::create_invalid_config(wrong_key_alias_toml)
            .expect("Config with [validation.token2022] alias should parse");

        assert!(
            config
                .validation
                .token_2022
                .is_mint_extension_blocked(ExtensionType::InterestBearingConfig),
            "InterestBearingConfig should be blocked via [validation.token2022] alias"
        );
        assert!(
            config.validation.token_2022.is_account_extension_blocked(ExtensionType::MemoTransfer),
            "MemoTransfer should be blocked via [validation.token2022] alias"
        );
    }

    #[test]
    fn test_token2022_extension_blocking_check() {
        let config = ConfigBuilder::new()
            .with_token2022_extensions(
                vec!["transfer_fee_config", "pausable"],
                vec!["memo_transfer"],
            )
            .build_config()
            .unwrap();

        assert!(config
            .validation
            .token_2022
            .is_mint_extension_blocked(ExtensionType::TransferFeeConfig));
        assert!(config.validation.token_2022.is_mint_extension_blocked(ExtensionType::Pausable));
        assert!(!config
            .validation
            .token_2022
            .is_mint_extension_blocked(ExtensionType::NonTransferable));

        assert!(config
            .validation
            .token_2022
            .is_account_extension_blocked(ExtensionType::MemoTransfer));
        assert!(!config
            .validation
            .token_2022
            .is_account_extension_blocked(ExtensionType::CpiGuard));
    }

    #[test]
    fn test_token2022_extension_blocking_without_initialize_uses_raw_extension_names() {
        let token_2022 = Token2022Config {
            blocked_mint_extensions: vec!["transfer_fee_config".to_string()],
            blocked_account_extensions: vec!["memo_transfer".to_string()],
            ..Token2022Config::default()
        };

        assert!(token_2022.is_mint_extension_blocked(ExtensionType::TransferFeeConfig));
        assert!(token_2022.is_account_extension_blocked(ExtensionType::MemoTransfer));
        assert!(!token_2022.is_mint_extension_blocked(ExtensionType::Pausable));
        assert!(!token_2022.is_account_extension_blocked(ExtensionType::CpiGuard));
    }

    #[test]
    fn test_fee_payer_policy_alt_partial_table_uses_defaults() {
        let mut toml_content = ConfigBuilder::new().build_toml();
        toml_content.push_str(
            r#"
[validation.fee_payer_policy.alt]
allow_create = true
"#,
        );

        let config: Config = toml::from_str(&toml_content)
            .expect("Config with partial [validation.fee_payer_policy.alt] should parse");

        assert!(config.validation.fee_payer_policy.alt.allow_create);
        assert!(!config.validation.fee_payer_policy.alt.allow_extend);
        assert!(!config.validation.fee_payer_policy.alt.allow_freeze);
        assert!(!config.validation.fee_payer_policy.alt.allow_deactivate);
        assert!(!config.validation.fee_payer_policy.alt.allow_close);
    }

    #[test]
    fn test_fee_payer_policy_token_2022_allow_reallocate_parsing() {
        let config = ConfigBuilder::new().build_config().unwrap();
        assert!(!config.validation.fee_payer_policy.token_2022.allow_reallocate);

        let mut toml_content = ConfigBuilder::new().build_toml();
        toml_content.push_str(
            r#"
[validation.fee_payer_policy.token_2022]
allow_reallocate = true
"#,
        );

        let config: Config = toml::from_str(&toml_content).expect(
            "Config with [validation.fee_payer_policy.token_2022] allow_reallocate should parse",
        );

        assert!(config.validation.fee_payer_policy.token_2022.allow_reallocate);
        assert!(!config.validation.fee_payer_policy.token_2022.allow_transfer);
    }

    #[test]
    fn test_fee_payer_policy_spl_token_partial_table_uses_defaults() {
        let mut toml_content = ConfigBuilder::new().build_toml();
        toml_content.push_str(
            r#"
[validation.fee_payer_policy.spl_token]
allow_transfer = true
"#,
        );

        let config: Config = toml::from_str(&toml_content)
            .expect("Config with partial [validation.fee_payer_policy.spl_token] should parse");

        assert!(config.validation.fee_payer_policy.spl_token.allow_transfer);
        assert!(!config.validation.fee_payer_policy.spl_token.allow_burn);
        assert!(!config.validation.fee_payer_policy.spl_token.allow_close_account);
        assert!(!config.validation.fee_payer_policy.spl_token.allow_withdraw_excess_lamports);
        assert!(!config.validation.fee_payer_policy.spl_token.allow_unwrap_lamports);
    }

    #[test]
    fn test_fee_payer_policy_nonce_partial_table_uses_defaults() {
        let mut toml_content = ConfigBuilder::new().build_toml();
        toml_content.push_str(
            r#"
[validation.fee_payer_policy.system.nonce]
allow_advance = true
"#,
        );

        let config: Config = toml::from_str(&toml_content)
            .expect("Config with partial [validation.fee_payer_policy.system.nonce] should parse");

        assert!(config.validation.fee_payer_policy.system.nonce.allow_advance);
        assert!(!config.validation.fee_payer_policy.system.nonce.allow_initialize);
        assert!(!config.validation.fee_payer_policy.system.nonce.allow_withdraw);
        assert!(!config.validation.fee_payer_policy.system.nonce.allow_authorize);
        assert!(!config.validation.fee_payer_policy.system.allow_assign);
    }

    #[test]
    fn test_kora_rpc_section_is_optional_and_partial_tables_use_defaults() {
        let toml_content = ConfigBuilder::new().build_toml();
        let config: Config =
            toml::from_str(&toml_content).expect("Config without [kora.rpc_failover] should parse");
        assert_eq!(config.kora.rpc_failover.attempt_timeout_seconds, 10);
        assert_eq!(config.kora.rpc_failover.request_timeout_seconds, 90);
        assert_eq!(config.kora.rpc_failover.failure_threshold, 3);
        assert_eq!(config.kora.rpc_failover.cooldown_seconds, 30);

        let mut toml_content = ConfigBuilder::new().build_toml();
        toml_content.push_str(
            r#"
[kora.rpc_failover]
attempt_timeout_seconds = 4
"#,
        );
        let config: Config =
            toml::from_str(&toml_content).expect("Partial [kora.rpc_failover] should parse");
        assert_eq!(config.kora.rpc_failover.attempt_timeout_seconds, 4);
        assert_eq!(config.kora.rpc_failover.request_timeout_seconds, 90);
        assert_eq!(config.kora.rpc_failover.failure_threshold, 3);
        assert_eq!(config.kora.rpc_failover.cooldown_seconds, 30);
    }

    #[test]
    fn test_cache_config_parsing() {
        let config = ConfigBuilder::new()
            .with_cache_config(Some("redis://localhost:6379"), true, 600, 120)
            .build_config()
            .unwrap();

        assert_eq!(config.kora.cache.url, Some("redis://localhost:6379".to_string()));
        assert!(config.kora.cache.enabled);
        assert_eq!(config.kora.cache.default_ttl, 600);
        assert_eq!(config.kora.cache.account_ttl, 120);
    }

    #[test]
    fn test_cache_config_default() {
        let config = ConfigBuilder::new().build_config().unwrap();

        assert_eq!(config.kora.cache.url, None);
        assert!(!config.kora.cache.enabled);
        assert_eq!(config.kora.cache.default_ttl, 300);
        assert_eq!(config.kora.cache.account_ttl, 60);
        assert_eq!(config.kora.cache.price_ttl, 0);
    }

    #[test]
    fn test_max_request_body_size_default() {
        let config = ConfigBuilder::new().build_config().unwrap();

        assert_eq!(config.kora.max_request_body_size, DEFAULT_MAX_REQUEST_BODY_SIZE);
        assert_eq!(config.kora.max_request_body_size, 2 * 1024 * 1024); // 2 MB
    }

    #[test]
    fn test_max_request_body_size_custom() {
        let custom_size = 10 * 1024 * 1024; // 10 MB
        let config =
            ConfigBuilder::new().with_max_request_body_size(custom_size).build_config().unwrap();

        assert_eq!(config.kora.max_request_body_size, custom_size);
    }

    #[test]
    fn test_signing_config_parsing() {
        let config = ConfigBuilder::new().with_signing_config(15, 5).build_config().unwrap();

        assert_eq!(config.kora.sign_timeout_seconds, 15);
        assert_eq!(config.kora.sign_max_retries, 5);
    }

    #[test]
    fn test_signing_config_defaults() {
        let config = ConfigBuilder::new().build_config().unwrap();

        assert_eq!(config.kora.sign_timeout_seconds, 10);
        assert_eq!(config.kora.sign_max_retries, 2);
    }

    #[test]
    fn test_signing_config_with_cache_and_methods() {
        // Regression test: signing fields must parse correctly regardless of TOML section ordering.
        let config = ConfigBuilder::new()
            .with_signing_config(15, 5)
            .with_cache_config(Some("http://localhost:6379"), true, 60, 3600)
            .with_enabled_methods(&[("get_blockhash", true), ("sign_transaction", false)])
            .build_config()
            .unwrap();

        assert_eq!(config.kora.sign_timeout_seconds, 15);
        assert_eq!(config.kora.sign_max_retries, 5);

        assert_eq!(config.kora.cache.url, Some("http://localhost:6379".to_string()));
        assert!(config.kora.cache.enabled);

        assert!(config.kora.enabled_methods.get_blockhash);
        assert!(!config.kora.enabled_methods.sign_transaction);
    }

    fn scoped_redis_env<F: FnOnce()>(value: Option<&str>, f: F) {
        let previous = std::env::var("KORA_REDIS_URL").ok();
        match value {
            Some(v) => std::env::set_var("KORA_REDIS_URL", v),
            None => std::env::remove_var("KORA_REDIS_URL"),
        }
        f();
        match previous {
            Some(v) => std::env::set_var("KORA_REDIS_URL", v),
            None => std::env::remove_var("KORA_REDIS_URL"),
        }
    }

    #[test]
    #[serial_test::serial]
    fn test_resolved_url_env_var_takes_priority_over_config() {
        let cfg = CacheConfig { url: Some("redis://config:6379".into()), ..Default::default() };
        scoped_redis_env(Some("redis://from-env:6379"), || {
            assert_eq!(cfg.resolved_url(), Some("redis://from-env:6379".into()));
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_resolved_url_falls_back_to_config_when_env_missing() {
        let cfg =
            CacheConfig { url: Some("redis://from-config:6379".into()), ..Default::default() };
        scoped_redis_env(None, || {
            assert_eq!(cfg.resolved_url(), Some("redis://from-config:6379".into()));
        });
    }

    #[test]
    #[serial_test::serial]
    fn test_resolved_url_returns_none_when_neither_set() {
        let cfg = CacheConfig::default();
        scoped_redis_env(None, || {
            assert_eq!(cfg.resolved_url(), None);
        });
    }

    // Match on the key name, not serde/toml phrasing (unstable across versions).
    fn assert_unknown_field_error(result: Result<Config, KoraError>, field: &str) {
        match result {
            Err(KoraError::InternalServerError(msg)) => {
                assert!(
                    msg.contains("Failed to parse config file"),
                    "expected parse failure wrapper, got: {msg}"
                );
                assert!(
                    msg.contains(field),
                    "expected offending key `{field}` named in error, got: {msg}"
                );
            }
            Err(e) => panic!("expected InternalServerError for unknown field `{field}`, got: {e}"),
            Ok(_) => panic!("expected error for unknown field `{field}`, but config loaded"),
        }
    }

    #[test]
    fn test_deny_unknown_fields_misspelled_fee_payer_policy_key() {
        let result = ConfigBuilder::new()
            .with_custom_section("[validation.fee_payer_policy.system]\nalow_transfer = false\n")
            .build_config();
        assert_unknown_field_error(result, "alow_transfer");
    }

    #[test]
    fn test_deny_unknown_fields_key_under_wrong_table() {
        // allow_burn belongs under spl_token / token_2022, not system
        let result = ConfigBuilder::new()
            .with_custom_section("[validation.fee_payer_policy.system]\nallow_burn = false\n")
            .build_config();
        assert_unknown_field_error(result, "allow_burn");
    }

    #[test]
    fn test_deny_unknown_fields_unknown_top_level_table() {
        let result =
            ConfigBuilder::new().with_custom_section("[unknown_section]\nfoo = 1\n").build_config();
        assert_unknown_field_error(result, "unknown_section");
    }

    #[test]
    fn test_deny_unknown_fields_unknown_kora_key() {
        let result = ConfigBuilder::new().with_custom_section("typo_key = 1\n").build_config();
        // typo_key is appended after [kora], so it lands in KoraConfig
        assert_unknown_field_error(result, "typo_key");
    }

    #[test]
    fn test_deny_unknown_fields_unknown_price_key() {
        let result = ConfigBuilder::new()
            .with_custom_section(
                "[validation.price]\ntype = \"margin\"\nmargin = 0.1\nunknown_price_field = 1\n",
            )
            .build_config();
        assert_unknown_field_error(result, "unknown_price_field");
    }

    #[test]
    fn test_deny_unknown_fields_unknown_usage_limit_rule_key() {
        let result = ConfigBuilder::new()
            .with_custom_section(
                "[kora.usage_limit]\nenabled = true\nfallback_if_unavailable = true\n\n[[kora.usage_limit.rules]]\ntype = \"transaction\"\nmax = 10\nunknown_rule_field = true\n",
            )
            .build_config();
        assert_unknown_field_error(result, "unknown_rule_field");
    }

    #[test]
    fn test_legacy_api_key_backward_compatibility() {
        let toml_str = r#"
        api_key = "single-key"
        "#;
        let auth: AuthConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(auth.api_keys, Some(vec!["single-key".to_string()]));
    }

    #[test]
    fn test_api_keys_with_empty_strings_filtered() {
        let toml_str = r#"
        api_keys = ["valid-key", "  ", ""]
        "#;
        let auth: AuthConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(auth.api_keys, Some(vec!["valid-key".to_string()]));
    }

    #[test]
    fn test_api_keys_all_empty_strings_filtered() {
        let toml_str = r#"
        api_keys = ["", "  "]
        "#;
        let auth: AuthConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(auth.api_keys, None);
        assert_eq!(auth.has_resolved_auth(), false);
    }

    #[test]
    #[serial_test::serial]
    fn test_env_overridden_fields_multiple_keys_backup_dropped() {
        let mut auth = AuthConfig::default();
        auth.api_keys = Some(vec!["key1".to_string(), "key2".to_string()]);

        env::set_var("KORA_API_KEY", "env-key");

        let warnings = auth.env_overridden_fields();
        assert!(warnings.iter().any(|w| w.contains("overrides ALL 2 configured keys")));

        env::remove_var("KORA_API_KEY");
    }
}
