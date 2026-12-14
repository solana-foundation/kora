use super::ConfigValidator;
use crate::{
    config::{classify_cors_origins, Config, CorsOriginsClassification, TransactionPluginType},
    constant::{MAX_RECAPTCHA_SCORE, MIN_RECAPTCHA_SCORE},
    plugin::TransactionPluginRunner,
    validator::cache_validator::CacheValidator,
};
use solana_sdk::pubkey::Pubkey;
use std::str::FromStr;

const MIN_SIGN_TIMEOUT_SECONDS: u64 = 1;
const MIN_RPC_ATTEMPT_TIMEOUT_SECONDS: u64 = 1;
const MIN_RPC_FAILURE_THRESHOLD: u32 = 1;
const HIGH_SIGN_MAX_RETRIES_WARNING_THRESHOLD: u32 = 10;

impl ConfigValidator {
    pub(super) fn check_server(
        config: &Config,
        errors: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        if config.kora.rate_limit == 0 {
            warnings.push("Rate limit is set to 0 - this will block all requests".to_string());
        }

        if config.kora.global_rate_limit == Some(0) {
            warnings
                .push("Global rate limit is set to 0 - this will block all requests".to_string());
        }

        if u32::try_from(config.kora.max_request_body_size).is_err() {
            errors.push(format!(
                "max_request_body_size must be at most {}, got: {}",
                u32::MAX,
                config.kora.max_request_body_size
            ));
        }

        if config.metrics.enabled
            && config.metrics.fee_payer_balance.enabled
            && config.metrics.fee_payer_balance.expiry_seconds == 0
        {
            errors.push(
                "metrics.fee_payer_balance.expiry_seconds must be at least 1 second when fee payer balance metrics are enabled"
                    .to_string(),
            );
        }

        // Validate CORS origins
        match classify_cors_origins(&config.kora.cors_allow_origins) {
            CorsOriginsClassification::Empty => {
                warnings.push(
                    "cors_allow_origins is empty - all cross-origin requests will be blocked"
                        .to_string(),
                );
            }
            CorsOriginsClassification::Wildcard { has_redundant } => {
                if has_redundant {
                    warnings.push("cors_allow_origins contains '*' alongside specific origin(s). The specific origin(s) are redundant and will be silently ignored.".to_string());
                }
            }
            CorsOriginsClassification::AllInvalid => {
                warnings.push("cors_allow_origins contains no valid origin(s) (must be e.g., 'https://your-app.com') - all cross-origin requests will be blocked".to_string());
            }
            CorsOriginsClassification::ValidWithSomeInvalid { invalid_origins, .. } => {
                warnings.push(format!("cors_allow_origins contains {} invalid origin(s) that will be silently filtered out at runtime", invalid_origins.len()));
            }
            CorsOriginsClassification::AllValid { .. } => {}
        }

        if let Some(payment_address) = &config.kora.payment_address {
            if let Err(e) = Pubkey::from_str(payment_address) {
                errors.push(format!("Invalid payment address: {e}"));
            }
        }

        let score_threshold = config.kora.auth.recaptcha_score_threshold;
        if !(MIN_RECAPTCHA_SCORE..=MAX_RECAPTCHA_SCORE).contains(&score_threshold) {
            errors.push(format!(
                "recaptcha_score_threshold must be between {MIN_RECAPTCHA_SCORE} and {MAX_RECAPTCHA_SCORE}, got: {score_threshold}"
            ));
        }

        let methods = &config.kora.enabled_methods;
        if !methods.iter().any(|enabled| enabled) {
            warnings.push(
                "All rpc methods are disabled - this will block all functionality".to_string(),
            );
        }

        if config.kora.sign_timeout_seconds < MIN_SIGN_TIMEOUT_SECONDS {
            errors.push("sign_timeout_seconds must be at least 1 second".to_string());
        }
        if config.kora.sign_max_retries > HIGH_SIGN_MAX_RETRIES_WARNING_THRESHOLD {
            warnings.push(format!(
                "sign_max_retries ({}) is very high - consider reducing to prevent long request hangs",
                config.kora.sign_max_retries
            ));
        }

        let rpc = &config.kora.rpc_failover;
        if rpc.attempt_timeout_seconds < MIN_RPC_ATTEMPT_TIMEOUT_SECONDS {
            errors.push(
                "[kora.rpc_failover] attempt_timeout_seconds must be at least 1 second".to_string(),
            );
        }
        if rpc.request_timeout_seconds < rpc.attempt_timeout_seconds {
            errors.push(format!(
                "[kora.rpc_failover] request_timeout_seconds ({}) must be at least attempt_timeout_seconds ({})",
                rpc.request_timeout_seconds, rpc.attempt_timeout_seconds
            ));
        }
        if rpc.failure_threshold < MIN_RPC_FAILURE_THRESHOLD {
            errors.push("[kora.rpc_failover] failure_threshold must be at least 1".to_string());
        }
        if rpc.cooldown_seconds == 0 {
            warnings.push(
                "[kora.rpc_failover] cooldown_seconds is 0 - a failing endpoint is retried on every call"
                    .to_string(),
            );
        }

        let mut unique_plugins = std::collections::HashSet::new();
        for plugin in &config.kora.plugins.enabled {
            if !unique_plugins.insert(plugin.clone()) {
                warnings.push(format!("Duplicate transaction plugin configured: {:?}", plugin));
            }
        }

        if !config.kora.plugins.create_account_only_via.programs.is_empty()
            && !config.kora.plugins.enabled.contains(&TransactionPluginType::CreateAccountOnlyVia)
        {
            errors.push(
                "[kora.plugins.create_account_only_via] programs is set but create_account_only_via \
                 is not in [kora.plugins] enabled, so the rule is not enforced"
                    .to_string(),
            );
        }

        if config.kora.plugins.starkraft.is_some()
            && !config.kora.plugins.enabled.contains(&TransactionPluginType::Starkraft)
        {
            errors.push(
                "[kora.plugins.starkraft] is set but starkraft is not in [kora.plugins] enabled, \
                 so sessions are not checked"
                    .to_string(),
            );
        }

        if config.kora.plugins.pq_key_registry.is_some()
            && !config.kora.plugins.enabled.contains(&TransactionPluginType::PqKeyRegistry)
        {
            errors.push(
                "[kora.plugins.pq_key_registry] is set but pq_key_registry is not in \
                 [kora.plugins] enabled, so registrations are not checked"
                    .to_string(),
            );
        }

        let (plugin_errors, plugin_warnings) = TransactionPluginRunner::validate_config(config);
        errors.extend(plugin_errors);
        warnings.extend(plugin_warnings);
    }

    pub(super) fn check_bundle(config: &Config, errors: &mut Vec<String>) {
        if config.kora.bundle.enabled && config.kora.bundle.jito.simulate_bundle_url.is_none() {
            errors.push(
                "Bundle support is enabled but jito.simulate_bundle_url is not set. \
                simulateBundle is a Jito-Solana RPC method and requires a compatible RPC URL \
                (e.g. a Jito-Solana node, Helius, or QuickNode with Jito add-on)."
                    .to_string(),
            );
        }
    }

    pub(super) fn check_auth(config: &Config, warnings: &mut Vec<String>) {
        let has_auth = config.kora.auth.has_resolved_auth();
        if !has_auth {
            warnings.push(
                "⚠️  SECURITY: No authentication configured (neither api_keys nor hmac_secret). \
                Authentication is strongly recommended for production deployments. \
                Consider enabling api_keys or hmac_secret in [kora.auth]."
                    .to_string(),
            );

            if config.kora.usage_limit.enabled && !config.validation.is_payment_required() {
                warnings.push(
                    "⚠️  SECURITY: usage_limit is enabled with free pricing and no authentication. \
                    Quotas are keyed by the caller-supplied user_id, so any caller can pick a fresh \
                    user_id to get a new quota. Configure api_keys or hmac_secret in [kora.auth]."
                        .to_string(),
                );
            }
        }

        // The running server resolves auth env-first, so a stale KORA_* environment variable
        // silently overrides a rotated kora.toml secret and keeps the retired credential valid.
        warnings.extend(config.kora.auth.env_overridden_fields());
    }

    pub(super) async fn check_caches(
        config: &Config,
        errors: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        let usage_config = &config.kora.usage_limit;
        if usage_config.enabled {
            if usage_config.rules.is_empty() {
                errors.push(
                    "usage_limit.enabled is true but no rules are configured; add at least one \
                     [[kora.usage_limit.rules]] or set enabled = false"
                        .to_string(),
                );
            }
            if let Err(e) = usage_config.build_rules() {
                errors.push(e.to_string());
            }

            let (usage_errors, usage_warnings) = CacheValidator::validate(usage_config).await;
            errors.extend(usage_errors);
            warnings.extend(usage_warnings);
        }

        if config.kora.cache.enabled {
            let (cache_errors, cache_warnings) =
                CacheValidator::validate_rpc_cache(&config.kora.cache).await;
            errors.extend(cache_errors);
            warnings.extend(cache_warnings);
        }
    }
}
