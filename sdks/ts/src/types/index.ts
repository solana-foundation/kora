import { Instruction, type TransactionSigner } from '@solana/kit';

/**
 * Parameters for signing a transaction.
 */
export interface SignTransactionRequest {
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional signer address for the transaction */
    signer_key?: string;
    /** Base64-encoded transaction to sign */
    transaction: string;
    /** Optional user ID for usage tracking (required when pricing is free and usage tracking is enabled) */
    user_id?: string;
}

/**
 * The transaction lifecycle milestone the server waits for before responding,
 * ordered by increasing assurance: `signed` < `sent` < `confirmed`:
 * - `confirmed`: wait for on-chain confirmation (default)
 * - `sent`: return once the RPC node accepts the transaction
 * - `signed`: return as soon as signing completes and broadcast in the background
 */
export type RespondAfter = 'confirmed' | 'sent' | 'signed';

/**
 * Parameters for signing and sending a transaction.
 */
export interface SignAndSendTransactionRequest {
    /** Optional milestone to wait for before responding (defaults to "confirmed") */
    respond_after?: RespondAfter;
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional signer address for the transaction */
    signer_key?: string;
    /** Base64-encoded transaction to sign and send */
    transaction: string;
    /** Optional user ID for usage tracking (required when pricing is free and usage tracking is enabled) */
    user_id?: string;
}

/**
 * Parameters for signing a bundle of transactions.
 */
export interface SignBundleRequest {
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional indices of transactions to sign (defaults to all if not specified) */
    sign_only_indices?: number[];
    /** Optional signer address for the transactions */
    signer_key?: string;
    /** Array of base64-encoded transactions to sign */
    transactions: string[];
    /** Optional user ID for usage tracking (required when pricing is free and usage tracking is enabled) */
    user_id?: string;
}

/**
 * Parameters for signing and sending a bundle of transactions via Jito.
 */
export interface SignAndSendBundleRequest {
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional indices of transactions to sign (defaults to all if not specified) */
    sign_only_indices?: number[];
    /** Optional signer address for the transactions */
    signer_key?: string;
    /** Array of base64-encoded transactions to sign and send */
    transactions: string[];
    /** Optional user ID for usage tracking (required when pricing is free and usage tracking is enabled) */
    user_id?: string;
}

/**
 * Parameters for estimating transaction fees.
 */
export interface EstimateTransactionFeeRequest {
    /** Mint address of the token to calculate fees in */
    fee_token?: string;
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional signer address for the transaction */
    signer_key?: string;
    /** Base64-encoded transaction to estimate fees for */
    transaction: string;
}

/**
 * Parameters for estimating bundle fees.
 */
export interface EstimateBundleFeeRequest {
    /** Mint address of the token to calculate fees in */
    fee_token?: string;
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional indices of transactions to estimate fees for (defaults to all if not specified) */
    sign_only_indices?: number[];
    /** Optional signer address for the transactions */
    signer_key?: string;
    /** Array of base64-encoded transactions to estimate fees for */
    transactions: string[];
}

/**
 * Parameters for getting a payment instruction.
 */
export interface GetPaymentInstructionRequest {
    /** Mint address of the token to calculate fees in */
    fee_token: string;
    /** Optional signer verification during transaction simulation (defaults to false) */
    sig_verify?: boolean;
    /** Optional signer address for the transaction */
    signer_key?: string;
    /** The wallet owner that will be making the token payment.
     *  Accepts a plain address string or a TransactionSigner. When a TransactionSigner is provided,
     *  it is used as the transfer authority on the payment instruction, preserving signer identity
     *  and avoiding conflicts with other instructions that reference the same address. */
    source_wallet: TransactionSigner | string;
    /** The token program id to use for the payment (defaults to TOKEN_PROGRAM_ID) */
    token_program_id?: string;
    /** Base64-encoded transaction to estimate fees for */
    transaction: string;
}

/**
 * Response from signing a transaction.
 */
export interface SignTransactionResponse {
    /** Base64-encoded signed transaction */
    signed_transaction: string;
    /** Public key of the signer used to sign the transaction */
    signer_pubkey: string;
    /**
     * Whether a Lighthouse fee payer assertion was appended before signing. Reports only
     * the assertion; the message may differ from the request for other reasons (a request
     * with an empty signature array gets a fresh blockhash). Sign the returned transaction.
     */
    lighthouse_assertion_added: boolean;
}

/**
 * Response from signing and sending a transaction.
 */
export interface SignAndSendTransactionResponse {
    /** Transaction signature */
    signature: string;
    /** Base64-encoded signed transaction */
    signed_transaction: string;
    /** Public key of the signer used to send the transaction */
    signer_pubkey: string;
}

/**
 * Response from signing a bundle of transactions.
 */
export interface SignBundleResponse {
    /** Array of base64-encoded signed transactions */
    signed_transactions: string[];
    /** Public key of the signer used to sign the transactions */
    signer_pubkey: string;
}

/**
 * Response from signing and sending a bundle of transactions via Jito.
 */
export interface SignAndSendBundleResponse {
    /** UUID of the submitted Jito bundle */
    bundle_uuid: string;
    /** Array of base64-encoded signed transactions */
    signed_transactions: string[];
    /** Public key of the signer used to sign the transactions */
    signer_pubkey: string;
}

/**
 * Response containing the latest blockhash.
 */
export interface GetBlockhashResponse {
    /** Base58-encoded blockhash */
    blockhash: string;
}

/**
 * Response containing the server version.
 */
export interface GetVersionResponse {
    /** Server version string */
    version: string;
}

/**
 * Response containing supported token mint addresses.
 */
export interface GetSupportedTokensResponse {
    /** Array of supported token mint addresses */
    tokens: string[];
}

/**
 * Response containing estimated transaction fees.
 */
export interface EstimateTransactionFeeResponse {
    /** Transaction fee in lamports */
    fee_in_lamports: number;
    /**
     * Transaction fee in the requested token (in decimals value of the token, e.g. 10^6 for USDC)
     */
    fee_in_token?: number;
    /** Public key of the payment destination */
    payment_address: string;
    /** Public key of the signer used to estimate the fee */
    signer_pubkey: string;
}

/**
 * Response containing estimated bundle fees.
 */
export interface EstimateBundleFeeResponse {
    /** Total bundle fee in lamports across all transactions */
    fee_in_lamports: number;
    /**
     * Total bundle fee in the requested token (in decimals value of the token, e.g. 10^6 for USDC)
     */
    fee_in_token?: number;
    /** Public key of the payment destination */
    payment_address: string;
    /** Public key of the signer used to estimate the fee */
    signer_pubkey: string;
}

/**
 * Response containing the payer signer and payment destination.
 */
export interface GetPayerSignerResponse {
    /** Public key of the payment destination */
    payment_address: string;
    /** Public key of the payer signer */
    signer_address: string;
}

/**
 * Response containing a payment instruction.
 */
export interface GetPaymentInstructionResponse {
    /** Base64-encoded original transaction */
    original_transaction: string;
    /** Public key of the payment destination */
    payment_address: string;
    /** Payment amount in the requested token */
    payment_amount: number;
    /** Base64-encoded payment instruction */
    payment_instruction: Instruction;
    /** Mint address of the token used for payment */
    payment_token: string;
    /** Public key of the payer signer */
    signer_address: string;
}

export type PriceSource = 'Jupiter' | 'CoinGecko' | 'Custom' | 'Mock';

/**
 * Validation configuration for the Kora server.
 */
export interface ValidationConfig {
    /** List of allowed Solana program IDs, or "All" to allow any program. */
    allowed_programs: 'All' | string[];
    /** Programs that may run only when no instruction for them includes the fee payer, or "All". */
    sponsor_only_programs?: 'All' | string[];
    /** List of SPL tokens accepted for paid transactions */
    allowed_spl_paid_tokens: string[];
    /** Token mints the node supports; fee payer token outflows are limited to these mints */
    allowed_tokens: string[];
    /** Transaction message versions the node accepts */
    allowed_transaction_versions?: ('legacy' | 0 | 1)[];
    /** List of blocked account addresses */
    disallowed_accounts: string[];
    /** Policy controlling fee payer permissions */
    fee_payer_policy: FeePayerPolicy;
    /** Maximum allowed transaction value in lamports */
    max_allowed_lamports: number;
    /** Maximum number of signatures allowed per transaction */
    max_signatures: number;
    /** Pricing model configuration */
    price: PriceConfig;
    /** Price oracle source for token conversions */
    price_source: PriceSource;
    /** Token2022 configuration */
    token2022: Token2022Config;
}

/**
 * Blocked extensions for Token2022.
 */
export interface Token2022Config {
    /** Allow confidential Token-2022 transfer instructions instead of rejecting them */
    allow_confidential_transfers?: boolean;
    /** Allow Token-2022 token-group interface instructions instead of rejecting them */
    allow_token_group_instructions?: boolean;
    /** Allow Token-2022 token-metadata interface instructions instead of rejecting them */
    allow_token_metadata_instructions?: boolean;
    /** List of blocked account extensions */
    blocked_account_extensions: string[];
    /** List of blocked mint extensions */
    blocked_mint_extensions: string[];
}

/**
 * Pricing model for transaction fees.
 * @remarks
 * - `margin`: Adds a percentage margin to base fees
 * - `fixed`: Charges a fixed amount in a specific token
 * - `free`: No additional fees charged
 */
export type PriceModel =
    | { amount: number; token: string; type: 'fixed' }
    | { margin: number; type: 'margin' }
    | { type: 'free' };

export type PriceConfig = PriceModel;

/**
 * Enabled status for methods for the Kora server.
 */
export interface EnabledMethods {
    /** Whether the estimate_bundle_fee method is enabled (requires bundle.enabled = true) */
    estimate_bundle_fee: boolean;
    /** Whether the estimate_transaction_fee method is enabled */
    estimate_transaction_fee: boolean;
    /** Whether the get_blockhash method is enabled */
    get_blockhash: boolean;
    /** Whether the get_config method is enabled */
    get_config: boolean;
    /** Whether the get_payer_signer method is enabled */
    get_payer_signer: boolean;
    /** Whether the get_supported_tokens method is enabled */
    get_supported_tokens: boolean;
    /** Whether the get_version method is enabled */
    get_version: boolean;
    /** Whether the liveness method is enabled */
    liveness: boolean;
    /** Whether the sign_and_send_bundle method is enabled (requires bundle.enabled = true) */
    sign_and_send_bundle: boolean;
    /** Whether the sign_and_send_transaction method is enabled */
    sign_and_send_transaction: boolean;
    /** Whether the sign_bundle method is enabled (requires bundle.enabled = true) */
    sign_bundle: boolean;
    /** Whether the sign_transaction method is enabled */
    sign_transaction: boolean;
    /** Whether the transfer_transaction method is enabled */
    transfer_transaction: boolean;
}

/**
 * Kora server configuration.
 */
export interface Config {
    /** Enabled methods */
    enabled_methods: EnabledMethods;
    /** Array of public keys of the fee payer accounts (signer pool) */
    fee_payers: string[];
    /** Validation rules and constraints */
    validation_config: ValidationConfig;
}

/**
 * Nonce instruction policy
 */
export interface NonceInstructionPolicy {
    /** Allow fee payer to advance nonce accounts */
    allow_advance: boolean;
    /** Allow fee payer to authorize nonce accounts */
    allow_authorize: boolean;
    /** Allow fee payer to initialize nonce accounts */
    allow_initialize: boolean;
    /** Allow fee payer to withdraw from nonce accounts */
    allow_withdraw: boolean;
}

/**
 * System instruction policy
 */
export interface SystemInstructionPolicy {
    /** Allow fee payer to be the account in System Allocate/AllocateWithSeed */
    allow_allocate: boolean;
    /** Allow fee payer to be the authority in System Assign/AssignWithSeed */
    allow_assign: boolean;
    /** Allow fee payer to be the payer in System CreateAccount/CreateAccountWithSeed */
    allow_create_account: boolean;
    /** Allow fee payer to be the sender in System Transfer/TransferWithSeed */
    allow_transfer: boolean;
    /** Nested policy for nonce account operations */
    nonce: NonceInstructionPolicy;
}

/**
 * SPL Token instruction policy
 */
export interface SplTokenInstructionPolicy {
    /** Allow fee payer to approve SPL token delegates */
    allow_approve: boolean;
    /** Allow fee payer to burn SPL tokens */
    allow_burn: boolean;
    /** Allow fee payer to close SPL token accounts */
    allow_close_account: boolean;
    /** Allow fee payer to freeze SPL token accounts */
    allow_freeze_account: boolean;
    /** Allow fee payer to initialize SPL token accounts */
    allow_initialize_account: boolean;
    /** Allow fee payer to initialize SPL token mints */
    allow_initialize_mint: boolean;
    /** Allow fee payer to initialize SPL multisig accounts */
    allow_initialize_multisig: boolean;
    /** Allow fee payer to mint SPL tokens */
    allow_mint_to: boolean;
    /** Allow fee payer to revoke SPL token delegates */
    allow_revoke: boolean;
    /** Allow fee payer to set authority on SPL token accounts */
    allow_set_authority: boolean;
    /** Allow fee payer to thaw SPL token accounts */
    allow_thaw_account: boolean;
    /** Allow fee payer to be source in SPL token transfers */
    allow_transfer: boolean;
    /** Allow fee payer to be the authority in SPL Token UnwrapLamports instructions */
    allow_unwrap_lamports: boolean;
    /** Allow fee payer to be the authority in SPL Token WithdrawExcessLamports instructions */
    allow_withdraw_excess_lamports: boolean;
}

/**
 * Token2022 instruction policy
 */
export interface Token2022InstructionPolicy {
    /** Allow fee payer to approve Token2022 delegates */
    allow_approve: boolean;
    /** Allow fee payer to burn Token2022 tokens */
    allow_burn: boolean;
    /** Allow fee payer to close Token2022 accounts */
    allow_close_account: boolean;
    /** Allow fee payer to freeze Token2022 accounts */
    allow_freeze_account: boolean;
    /** Allow fee payer to initialize Token2022 accounts */
    allow_initialize_account: boolean;
    /** Allow fee payer to be planted as a future Token2022 extension authority or delegate during extension initialization */
    allow_initialize_extension_authority: boolean;
    /** Allow fee payer to sign as mint authority in Token2022 TokenMetadata Initialize and TokenGroup InitializeGroup instructions */
    allow_initialize_interface_extension: boolean;
    /** Allow fee payer to initialize Token2022 mints */
    allow_initialize_mint: boolean;
    /** Allow fee payer to initialize Token2022 multisig accounts */
    allow_initialize_multisig: boolean;
    /** Allow fee payer to mint Token2022 tokens */
    allow_mint_to: boolean;
    /** Allow fee payer to fund or authorize Token2022 Reallocate (funding the grow also requires system.allow_transfer) */
    allow_reallocate: boolean;
    /** Allow fee payer to revoke Token2022 delegates */
    allow_revoke: boolean;
    /** Allow fee payer to set authority on Token2022 accounts */
    allow_set_authority: boolean;
    /** Allow fee payer to thaw Token2022 accounts */
    allow_thaw_account: boolean;
    /** Allow fee payer to be source in Token2022 transfers */
    allow_transfer: boolean;
    /** Allow fee payer to be the authority in Token2022 UnwrapLamports instructions */
    allow_unwrap_lamports: boolean;
    /** Allow fee payer to be the current authority for Token2022 extension update/admin instructions */
    allow_update_extension_authority: boolean;
    /** Allow fee payer to be the authority in Token2022 WithdrawExcessLamports instructions */
    allow_withdraw_excess_lamports: boolean;
    /** Allow fee payer to be the withdraw-withheld authority in Token2022 WithdrawWithheldTokens instructions */
    allow_withdraw_withheld_tokens: boolean;
}

/**
 * Policy controlling what actions the fee payer can perform.
 */
export interface FeePayerPolicy {
    /** SPL Token program instruction policies */
    spl_token: SplTokenInstructionPolicy;
    /** System program instruction policies */
    system: SystemInstructionPolicy;
    /** Token2022 program instruction policies */
    token_2022: Token2022InstructionPolicy;
}

/**
 * JSON-RPC error object.
 */
export interface RpcError {
    /** Error code */
    code: number;
    /** Optional structured data about the error */
    data?: {
        error_type: string;
    };
    /** Human-readable error message */
    message: string;
}

/**
 * JSON-RPC request structure.
 * @typeParam T - Type of the params object
 */
export interface RpcRequest<T> {
    /** Request ID */
    id: number;
    /** JSON-RPC version */
    jsonrpc: '2.0';
    /** RPC method name */
    method: string;
    /** Method parameters */
    params: T;
}
/**
 * Authentication headers for API requests.
 */
export interface AuthenticationHeaders {
    /** API key for simple authentication */
    'x-api-key'?: string;
    /** HMAC SHA256 signature of timestamp + body */
    'x-hmac-signature'?: string;
    /** reCAPTCHA v3 token for bot protection */
    'x-recaptcha-token'?: string;
    /** Unix timestamp for HMAC authentication */
    'x-timestamp'?: string;
}

/**
 * Options for initializing a Kora client.
 */
export interface KoraClientOptions {
    /** Optional API key for authentication */
    apiKey?: string;
    /**
     * Optional callback to get a reCAPTCHA v3 token for bot protection.
     * Called for every request when provided; server determines which methods require it.
     * @example Browser: `() => grecaptcha.execute('site-key', { action: 'sign' })`
     * @example Testing: `() => 'test-token'`
     */
    getRecaptchaToken?: () => Promise<string> | string;
    /** Optional HMAC secret for signature-based authentication */
    hmacSecret?: string;
    /** URL of the Kora RPC server */
    rpcUrl: string;
}

import type {
    Address,
    Base64EncodedWireTransaction,
    Blockhash,
    Instruction as KitInstruction,
    Signature,
} from '@solana/kit';

import { KoraClient } from '../client.js';

/** Configuration options for the Kora Kit plugin */
export interface KoraPluginConfig {
    /** Optional API key for authentication */
    apiKey?: string;
    /** Kora RPC endpoint URL */
    endpoint: string;
    /**
     * Optional callback to get a reCAPTCHA v3 token for bot protection.
     * Called for every request when provided; server determines which methods require it.
     * @example Browser: `() => grecaptcha.execute('site-key', { action: 'sign' })`
     * @example Testing: `() => 'test-token'`
     */
    getRecaptchaToken?: () => Promise<string> | string;
    /** Optional HMAC secret for signature-based authentication */
    hmacSecret?: string;
    /** Existing Kora Client for reusing existing instance */
    koraClient?: KoraClient;
}

/** Plugin response for getPayerSigner with Kit Address types */
export interface KitPayerSignerResponse {
    /** Public key of the payment destination */
    payment_address: Address;
    /** Public key of the payer signer */
    signer_address: Address;
}

/** Plugin response for getBlockhash with Kit Blockhash type */
export interface KitBlockhashResponse {
    /** Base58-encoded blockhash */
    blockhash: Blockhash;
}

/** Plugin response for getSupportedTokens with Kit Address types */
export interface KitSupportedTokensResponse {
    /** Array of supported token mint addresses */
    tokens: Address[];
}

/** Plugin response for estimateTransactionFee with Kit Address types */
export interface KitEstimateFeeResponse {
    /** Transaction fee in lamports */
    fee_in_lamports: number;
    /** Transaction fee in the requested token */
    fee_in_token?: number;
    /** Public key of the payment destination */
    payment_address: Address;
    /** Public key of the signer used to estimate the fee */
    signer_pubkey: Address;
}

/** Plugin response for signTransaction with Kit types */
export interface KitSignTransactionResponse {
    /** Base64-encoded signed transaction */
    signed_transaction: Base64EncodedWireTransaction;
    /** Public key of the signer used to sign the transaction */
    signer_pubkey: Address;
    /** Whether a Lighthouse fee payer assertion was appended before signing */
    lighthouse_assertion_added: boolean;
}

/** Plugin response for signAndSendTransaction with Kit types */
export interface KitSignAndSendTransactionResponse {
    /** Transaction signature */
    signature: Signature;
    /** Base64-encoded signed transaction */
    signed_transaction: Base64EncodedWireTransaction;
    /** Public key of the signer used to send the transaction */
    signer_pubkey: Address;
}

/** Plugin response for getPaymentInstruction with Kit types */
export interface KitPaymentInstructionResponse {
    /** Base64-encoded original transaction */
    original_transaction: Base64EncodedWireTransaction;
    /** Public key of the payment destination */
    payment_address: Address;
    /** Payment amount in the requested token */
    payment_amount: number;
    /** Payment instruction */
    payment_instruction: KitInstruction;
    /** Mint address of the token used for payment */
    payment_token: Address;
    /** Public key of the payer signer */
    signer_address: Address;
}

/** Plugin response for getConfig with Kit Address types */
export interface KitConfigResponse {
    /** Enabled methods */
    enabled_methods: EnabledMethods;
    /** Array of public keys of the fee payer accounts (signer pool) */
    fee_payers: Address[];
    /** Validation rules and constraints */
    validation_config: KitValidationConfig;
}

/** Plugin response for estimateBundleFee with Kit types */
export interface KitEstimateBundleFeeResponse {
    /** Total bundle fee in lamports across all transactions */
    fee_in_lamports: number;
    /** Total bundle fee in the requested token */
    fee_in_token?: number;
    /** Public key of the payment destination */
    payment_address: Address;
    /** Public key of the signer used to estimate the fee */
    signer_pubkey: Address;
}

/** Plugin response for signBundle with Kit types */
export interface KitSignBundleResponse {
    /** Array of base64-encoded signed transactions */
    signed_transactions: Base64EncodedWireTransaction[];
    /** Public key of the signer used to sign the transactions */
    signer_pubkey: Address;
}

/** Plugin response for signAndSendBundle with Kit types */
export interface KitSignAndSendBundleResponse {
    /** UUID of the submitted Jito bundle */
    bundle_uuid: string;
    /** Array of base64-encoded signed transactions */
    signed_transactions: Base64EncodedWireTransaction[];
    /** Public key of the signer used to sign the transactions */
    signer_pubkey: Address;
}

/** Plugin validation config with Kit Address types */
export interface KitValidationConfig {
    /** List of allowed Solana program IDs, or "All" to allow any program. */
    allowed_programs: 'All' | Address[];
    /** Programs that may run only when no instruction for them includes the fee payer, or "All". */
    sponsor_only_programs?: 'All' | Address[];
    /** List of SPL tokens accepted for paid transactions */
    allowed_spl_paid_tokens: Address[];
    /** List of allowed token mint addresses for fee payment */
    allowed_tokens: Address[];
    /** Transaction message versions the node accepts */
    allowed_transaction_versions?: ('legacy' | 0 | 1)[];
    /** List of blocked account addresses */
    disallowed_accounts: Address[];
    /** Policy controlling fee payer permissions */
    fee_payer_policy: FeePayerPolicy;
    /** Maximum allowed transaction value in lamports */
    max_allowed_lamports: number;
    /** Maximum number of signatures allowed per transaction */
    max_signatures: number;
    /** Pricing model configuration */
    price: PriceConfig;
    /** Price oracle source for token conversions */
    price_source: PriceSource;
    /** Token2022 configuration */
    token2022: Token2022Config;
}

/**
 * Configuration for the {@link kora} bundle plugin.
 *
 * The user's signer is read from `client.identity` (set via `identity()` from
 * `@solana/kit-plugin-signer`), so this config intentionally omits any signer field.
 */
export interface KoraBundleConfig {
    readonly apiKey?: string;
    /** Compute unit limit written to the v1 message config. Estimated by simulation when omitted. */
    readonly computeUnitLimit?: number;
    readonly endpoint: string;
    readonly feeToken: Address;
    readonly getRecaptchaToken?: () => Promise<string> | string;
    readonly hmacSecret?: string;
    /**
     * Loaded accounts data size limit in bytes, written to the v1 message config. Estimated by simulation when
     * omitted. Simulation is skipped only when both this and `computeUnitLimit` are set.
     */
    readonly loadedAccountsDataSizeLimit?: number;
    /** Flat priority fee in lamports for the whole transaction, written to the v1 message config. */
    readonly priorityFeeLamports?: bigint;
    readonly rpcUrl: string;
    readonly tokenProgramId?: Address;
    readonly userId?: string;
}

/**
 * Configuration for {@link createKitKoraClient}.
 *
 * @deprecated Use {@link KoraBundleConfig} with the {@link kora} plugin instead.
 */
export interface KoraKitClientConfig extends KoraBundleConfig {
    readonly feePayerWallet: TransactionSigner;
}
