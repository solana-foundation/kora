use super::ConfigValidator;
use crate::{
    config::Config,
    constant::{
        BPF_LOADER_UPGRADEABLE_PROGRAM_ID, LIGHTHOUSE_PROGRAM_ID, LOADER_V4_PROGRAM_ID,
        STAKE_PROGRAM_ID, VOTE_PROGRAM_ID,
    },
    oracle::{coingecko::CoinGeckoPriceOracle, custom::CustomPriceOracle, PriceSource},
};
use solana_sdk::pubkey::Pubkey;
use solana_system_interface::program::ID as SYSTEM_PROGRAM_ID;
use solana_transaction::versioned::TransactionVersion;
use spl_token_2022_interface::ID as TOKEN_2022_PROGRAM_ID;
use spl_token_interface::ID as SPL_TOKEN_PROGRAM_ID;
use std::{collections::HashSet, str::FromStr};

impl ConfigValidator {
    pub(super) fn check_transaction_settings(
        config: &Config,
        errors: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        if config.validation.max_allowed_lamports == 0 {
            warnings
                .push("Max allowed lamports is 0 - this will block all SOL transfers".to_string());
        }

        if config.validation.max_signatures == 0 {
            warnings.push("Max signatures is 0 - this will block all transactions".to_string());
        }

        if config.validation.allowed_transaction_versions.is_empty() {
            errors.push(
                "allowed_transaction_versions is empty - this will block all transactions. \
                Remove it to allow all versions, or list the versions to accept"
                    .to_string(),
            );
        }

        for version in &config.validation.allowed_transaction_versions {
            if let TransactionVersion::Number(number) = version {
                if *number > 1 {
                    errors.push(format!(
                        "allowed_transaction_versions contains unsupported version {number}. \
                        Supported versions are \"legacy\", 0 and 1"
                    ));
                }
            }
        }

        if matches!(config.validation.price_source, PriceSource::Mock) {
            warnings.push("Using Mock price source - not suitable for production".to_string());
        }

        if matches!(config.validation.price_source, PriceSource::Jupiter)
            && std::env::var("JUPITER_API_KEY").is_err()
        {
            errors.push(
                "JUPITER_API_KEY environment variable not set. Required when price_source = Jupiter".to_string()
            );
        }

        match config.validation.price_source {
            PriceSource::CoinGecko => {
                if let Err(e) = CoinGeckoPriceOracle::new() {
                    errors.push(e.to_string());
                }
            }
            PriceSource::Custom => match &config.validation.custom_price_source {
                None => errors.push(
                    "price_source = Custom requires [validation.custom_price_source]".to_string(),
                ),
                Some(custom) => {
                    if let Err(e) = CustomPriceOracle::new(custom) {
                        errors.push(e.to_string());
                    }
                }
            },
            PriceSource::Jupiter | PriceSource::Mock => {}
        }

        if config.validation.price_source != PriceSource::Custom
            && config.validation.custom_price_source.is_some()
        {
            warnings.push(
                "[validation.custom_price_source] is ignored unless price_source = Custom"
                    .to_string(),
            );
        }

        if matches!(config.validation.price_source, PriceSource::CoinGecko | PriceSource::Custom)
            && config.validation.max_price_staleness_slots > 0
        {
            errors.push(format!(
                "max_price_staleness_slots must be 0 when price_source = {:?}: it returns prices \
                 without a block id, so every price would be rejected as stale",
                config.validation.price_source
            ));
        }

        if config.validation.max_price_age_secs > 0 {
            match (&config.validation.price_source, &config.validation.custom_price_source) {
                (PriceSource::CoinGecko, _) => {}
                (PriceSource::Custom, Some(custom)) if custom.updated_at_pointer.is_some() => {}
                (PriceSource::Custom, _) => errors.push(
                    "max_price_age_secs requires custom_price_source.updated_at_pointer when \
                     price_source = Custom"
                        .to_string(),
                ),
                (source, _) => errors.push(format!(
                    "max_price_age_secs must be 0 when price_source = {source:?}: it returns \
                     prices without an update time, so every price would be rejected as stale"
                )),
            }
        }

        if config.validation.allow_durable_transactions {
            warnings.push(
                "⚠️  SECURITY: allow_durable_transactions is enabled. \
                Risk: Users can hold signed transactions indefinitely and execute them much later. \
                Token values may change, your fee payer may run low on funds, or you may no longer \
                want to subsidize these transactions. \
                Consider disabling durable transactions unless specifically required."
                    .to_string(),
            );
        }
    }

    pub(super) fn check_programs(
        config: &Config,
        errors: &mut Vec<String>,
        warnings: &mut Vec<String>,
    ) {
        let sponsor_only_configured = config.validation.sponsor_only_programs.is_all()
            || !config.validation.sponsor_only_programs.as_slice().is_empty();

        let is_wildcard = config.validation.allowed_programs.is_all();
        if is_wildcard {
            warnings.push(
                "allowed_programs is set to \"All\" — WILDCARD MODE: any program will be \
                 accepted. Ensure upstream policy enforcement and fee_payer_policy / \
                 disallowed_accounts are configured to bound drainage risk."
                    .to_string(),
            );
            if sponsor_only_configured {
                warnings.push(
                    "sponsor_only_programs has no effect while allowed_programs is \"All\""
                        .to_string(),
                );
            }
            if config.kora.bundle.enabled {
                warnings.push(
                    "Bundles are enabled with allowed_programs set to \"All\": bundle members are \
                     validated against standalone simulations, so an earlier member can change \
                     state that makes a later one move fee payer tokens or skip its payment when \
                     the bundle runs. Allowlist programs to prevent this."
                        .to_string(),
                );
            }
        } else if config.validation.allowed_programs.as_slice().is_empty() {
            if sponsor_only_configured {
                warnings.push(
                    "allowed_programs is empty: only transactions that never pass the fee payer \
                     to an instruction can be sponsored"
                        .to_string(),
                );
            } else {
                warnings.push(
                    "No allowed programs configured - this will block all transactions".to_string(),
                );
            }
        } else {
            if !config.validation.allowed_programs.contains(&SYSTEM_PROGRAM_ID.to_string()) {
                warnings.push("Missing System Program in allowed programs - SOL transfers and account operations will be blocked".to_string());
            }
            if !config.validation.allowed_programs.contains(&SPL_TOKEN_PROGRAM_ID.to_string())
                && !config.validation.allowed_programs.contains(&TOKEN_2022_PROGRAM_ID.to_string())
            {
                warnings.push("Missing Token Program in allowed programs - SPL token operations will be blocked".to_string());
            }
        }

        if !is_wildcard && config.validation.sponsor_only_programs.is_all() {
            warnings.push(
                "sponsor_only_programs is set to \"All\": Kora sponsors calls to any program \
                 that is never passed the fee payer. Bound the cost with max_allowed_lamports, \
                 usage limits or a paid price model."
                    .to_string(),
            );
        }

        for program in config.validation.sponsor_only_programs.as_slice() {
            if config.validation.allowed_programs.contains(program) {
                warnings.push(format!(
                    "Program {program} is in both allowed_programs and sponsor_only_programs; \
                     allowed_programs wins"
                ));
            }
        }

        if !is_wildcard {
            Self::warn_unvalidated_programs(
                config.validation.allowed_programs.as_slice(),
                warnings,
            );
        }

        if config.kora.lighthouse.enabled {
            let lighthouse_program = LIGHTHOUSE_PROGRAM_ID.to_string();
            if !is_wildcard && !config.validation.allowed_programs.contains(&lighthouse_program) {
                errors.push(format!(
                    "Lighthouse is enabled but {} is not in allowed_programs. Consider adding it to allowed_programs.",
                    LIGHTHOUSE_PROGRAM_ID
                ));
            }
            if config.validation.disallowed_accounts.contains(&lighthouse_program) {
                errors.push(format!(
                    "Lighthouse is enabled but {} is in disallowed_accounts. Consider removing it from disallowed_accounts.",
                    LIGHTHOUSE_PROGRAM_ID
                ));
            }

            let enabled_methods = &config.kora.enabled_methods;
            let mut unprotected_methods = Vec::new();
            if enabled_methods.sign_and_send_transaction {
                unprotected_methods.push("signAndSendTransaction");
            }
            if enabled_methods.sign_and_send_bundle {
                unprotected_methods.push("signAndSendBundle");
            }
            if !unprotected_methods.is_empty() {
                warnings.push(format!(
                    "Lighthouse is enabled but {} will NOT have fee payer protection. \
                    These methods send transactions directly to the network, so adding assertions \
                    would invalidate client signatures. Consider using signTransaction/signBundle instead.",
                    unprotected_methods.join(", ")
                ));
            }
        }

        let only_via_programs = (
            "[kora.plugins.create_account_only_via] programs",
            config.kora.plugins.create_account_only_via.programs.as_slice(),
        );
        let require_one_of_programs =
            ("require_one_of_programs", config.validation.require_one_of_programs.as_slice());

        for (field, pubkeys) in [
            ("allowed_programs", config.validation.allowed_programs.as_slice()),
            ("sponsor_only_programs", config.validation.sponsor_only_programs.as_slice()),
            require_one_of_programs,
            only_via_programs,
        ] {
            for pubkey_str in pubkeys {
                if Pubkey::from_str(pubkey_str).is_err() {
                    errors.push(format!("Invalid base58 pubkey format in {field}: '{pubkey_str}'"));
                }
            }
        }

        for program in require_one_of_programs.1 {
            if !config.validation.allowed_programs.contains(program)
                && !config.validation.sponsor_only_programs.contains(program)
            {
                errors.push(format!(
                    "Program {program} in require_one_of_programs must also be in allowed_programs or sponsor_only_programs"
                ));
            }
        }

        for program in only_via_programs.1 {
            if !config.validation.allowed_programs.contains(program) {
                errors.push(format!(
                    "Program {program} in {} must also be in allowed_programs",
                    only_via_programs.0
                ));
            }
        }
    }

    /// Warn about programs in `allowed_programs` that have no dedicated fee-payer
    /// instruction parser.
    ///
    /// Two tiers:
    /// 1. **High-risk native programs** (Vote, Stake) — these can directly control funds
    ///    without routing through inner System/SPL instructions. The fee payer is barred from
    ///    them outright, but their instruction data is not parsed, so a targeted warning is
    ///    emitted.
    /// 2. **Any other unrecognised program** — custom programs always use inner instructions
    ///    (System, SPL Token, Token-2022, ALT, Loader-v4) for actual fund movement, so only
    ///    those inner instructions are validated. This is a known, accepted limitation; an
    ///    informational warning is emitted so operators are aware.
    pub(super) fn warn_unvalidated_programs(
        allowed_programs: &[String],
        warnings: &mut Vec<String>,
    ) {
        let high_risk = [
            (VOTE_PROGRAM_ID.to_string(), "Vote Program"),
            (STAKE_PROGRAM_ID.to_string(), "Stake Program"),
        ];

        for (program_id, program_name) in &high_risk {
            if allowed_programs.contains(program_id) {
                warnings.push(format!(
                    "{program_name} ({program_id}) is in allowed_programs but has no \
                    instruction parser. Instructions for this program that reference the fee \
                    payer are always rejected, but authorities carried in instruction data are \
                    not checked against disallowed_accounts. Only add this program if you \
                    understand and accept the risk."
                ));
            }
        }

        let known_programs: HashSet<String> = [
            SYSTEM_PROGRAM_ID.to_string(),
            SPL_TOKEN_PROGRAM_ID.to_string(),
            TOKEN_2022_PROGRAM_ID.to_string(),
            solana_address_lookup_table_interface::program::ID.to_string(),
            spl_associated_token_account_interface::program::id().to_string(),
            solana_compute_budget_interface::id().to_string(),
            LIGHTHOUSE_PROGRAM_ID.to_string(),
            LOADER_V4_PROGRAM_ID.to_string(),
            BPF_LOADER_UPGRADEABLE_PROGRAM_ID.to_string(),
        ]
        .into_iter()
        .chain(high_risk.iter().map(|(id, _)| id.clone()))
        .collect();

        for program_id in allowed_programs {
            if !known_programs.contains(program_id) {
                warnings.push(format!(
                    "Program {program_id} in allowed_programs has no dedicated fee-payer \
                    instruction parser. Only inner instructions to standard programs \
                    (System, SPL Token, Token-2022, ALT) will be validated for fee-payer \
                    usage. This is a known limitation for custom programs."
                ));
            }
        }
    }
}
